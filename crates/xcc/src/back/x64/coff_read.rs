//! **Reading back a COFF object**, so a unit lowered by Cranelift can be linked.
//!
//! Linking used to refuse `--opt-level 0` and `1` with one sentence - "the Cranelift back end keeps
//! its sections to itself" - and that was true: this compiler's linker takes a [`super::coff::Image`],
//! which its own back end builds while it encodes, and Cranelift hands out a finished object file.
//! The object *is* the information the linker wants, in the format the linker also writes, so this
//! module reads it back with the same `object` crate that wrote it.
//!
//! Measured on what Cranelift actually emits for this target (`objdump` on `xcc -c --opt-level 0`):
//! two sections - `.text` and `.data` - with `REL32` relocations in the code and `ADDR64` in both the
//! code (a function's address as a register immediate) and the data. **No `.pdata`, no `.xdata`, no
//! `.debug$S`**, which is what the two empty fields below record:
//!
//! - **no unwind info**, so a program built at level 0 cannot be unwound through. Code that does not
//!   throw runs the same; a `catch` and a debugger's stack walk would not;
//! - **no line table**, so `--map` is refused below level 2 rather than printing an empty map.
//!
//! And one section of `.data`: `.data`, `.rdata` and `.bss` are concatenated in section order, each at
//! its own alignment, because this linker has one writable `.data`. A jump table that Cranelift puts
//! in `.rdata` therefore becomes writable data - which is where this compiler's own back end puts
//! every object anyway.

use object::read::coff::CoffFile;
use object::{
    Object, ObjectSection, ObjectSymbol, RelocationKind, RelocationTarget, SectionIndex,
    SectionKind,
};

use super::coff::{Data, DataRelocation, DataSymbol, Image, Placed};
use super::encode::{RelocKind, Relocation};

/// Read a COFF object - Cranelift's - into the image a link needs.
pub(crate) fn image(bytes: &[u8]) -> Result<Image, String> {
    let file = CoffFile::<&[u8]>::parse(bytes).map_err(|error| format!("{error}"))?;

    // Where each data section landed in the one `.data` this linker has.
    let mut text: Vec<u8> = Vec::new();
    let mut data: Vec<u8> = Vec::new();
    let mut align: u32 = 8;
    // **Keyed by `SectionIndex`, not by its `usize`.** A COFF symbol names its section by number and
    // an `ObjectSection` by its own index, and the two conventions are one apart: keying on `.0`
    // matched each symbol against the *previous* section, so a format string in `.rdata` resolved to
    // a variable in `.data` and `printf` printed nothing while every exit code agreed.
    // **A section's offset *and* its alignment**, because both are facts about the same section and
    // every object in it inherits the alignment: a `double` in `.data` and a byte in the one before it
    // must not be laid out the same way.
    let mut starts: std::collections::HashMap<SectionIndex, (u32, u32)> =
        std::collections::HashMap::new();
    for section in file.sections() {
        let body = section.data().map_err(|error| format!("{error}"))?;
        if section.name().unwrap_or("") == ".text" {
            text.extend_from_slice(body);
            continue;
        }
        if !matches!(
            section.kind(),
            SectionKind::Data | SectionKind::ReadOnlyData | SectionKind::UninitializedData
        ) {
            continue; // `.pdata`, `.xdata`, `.debug$S`: the module doc says why
        }
        let here = u32::try_from(section.align()).unwrap_or(1).max(1);
        align = align.max(here);
        while data.len() as u32 % here != 0 {
            data.push(0);
        }
        let base = data.len();
        starts.insert(section.index(), (base as u32, here));
        // **`.bss` has a size and no bytes.** An uninitialised global is laid out by the object with
        // `size` and an empty body, so copying the body alone gave the next section the *same* offset -
        // and a program whose globals were uninitialised printed nothing, because `.data`'s format
        // string had landed on top of them. Padded to the declared size, which is what `.bss` means.
        let want = usize::try_from(section.size()).unwrap_or(body.len());
        data.extend_from_slice(body);
        data.resize(base + want.max(body.len()), 0);
    }
    while data.len() % 8 != 0 {
        data.push(0);
    }

    let name_of = |index| -> String {
        file.symbol_by_index(index)
            .ok()
            .and_then(|symbol| symbol.name().ok())
            .unwrap_or("")
            .to_owned()
    };

    // Functions in `.text`, objects in a data section, and the names this unit needs from elsewhere.
    let mut functions: Vec<Placed> = Vec::new();
    let mut objects: Vec<DataSymbol> = Vec::new();
    let mut undefined: Vec<String> = Vec::new();
    for symbol in file.symbols() {
        let name = symbol.name().unwrap_or("").to_owned();
        if name.is_empty() {
            continue;
        }
        let Some(section) = symbol.section_index() else {
            if symbol.is_undefined() && !undefined.contains(&name) {
                undefined.push(name);
            }
            continue;
        };
        let offset = u32::try_from(symbol.address()).unwrap_or(0);
        let external = symbol.is_global() || symbol.is_weak();
        match starts.get(&section) {
            // **`.text` is the code, and the section it is in decides - not "any section I did not
            // concatenate".** Inferring a function from the absence of a data offset classified a
            // symbol in `.pdata` or `.tls` as a function at its own offset, which linked garbage the
            // moment such a section appeared.
            Some((base, align)) => objects.push(DataSymbol {
                size: u32::try_from(symbol.size()).unwrap_or(0),
                align: *align,
                // A Cranelift object's thread-local is reached through `_tls_index`, which this
                // linker does not define; `Compile::link` refuses `_Thread_local` below level 2
                // before a unit gets here, so nothing reaches this field as a lie.
                thread: false,
                name,
                offset: base + offset,
                external,
                tentative: false,
            }),
            None if is_text_section(&file, section) => functions.push(Placed {
                name,
                external,
                start: offset,
                relocations: Vec::new(),
            }),
            // A symbol in a section this linker has no place for: `.pdata`, `.debug$S`, `.tls`.
            // Named and dropped rather than mistaken for something.
            None => continue,
        }
    }

    // Relocations: code ones belong to the function whose bytes contain them, data ones to `.data`,
    // with the addend the field already holds - the linker's answer is `S + A`, which is what our
    // own `DataRelocation` records.
    let mut data_relocations: Vec<DataRelocation> = Vec::new();
    for section in file.sections() {
        let body = section.data().map_err(|error| format!("{error}"))?;
        let base = starts.get(&section.index()).map(|(offset, _)| *offset);
        let is_text = section.name().unwrap_or("") == ".text";
        if base.is_none() && !is_text {
            continue;
        }
        for (offset, relocation) in section.relocations() {
            let RelocationTarget::Symbol(index) = relocation.target() else {
                return Err(format!(
                    "a relocation in {} names a section, not a symbol",
                    section.name().unwrap_or("?")
                ));
            };
            let symbol = name_of(index);
            let at = u32::try_from(offset).unwrap_or(0);
            // `size()` is in **bits**, which is the `object` crate's convention: 32 is a four-byte
            // displacement, 64 an eight-byte address.
            let kind = match (relocation.kind(), relocation.size()) {
                (RelocationKind::Relative, 32) => RelocKind::Rel32,
                (RelocationKind::Absolute, 64) => RelocKind::Abs64,
                (how, size) => {
                    return Err(format!(
                        "a {size}-bit {how:?} relocation is not one this linker patches"
                    ))
                }
            };
            match base {
                Some(base) => data_relocations.push(DataRelocation {
                    offset: base + at,
                    symbol,
                    addend: read_u64(body, at as usize).unwrap_or(0) as i64,
                }),
                None => {
                    let owner = functions
                        .iter_mut()
                        .filter(|function| function.start <= at)
                        .max_by_key(|function| function.start);
                    match owner {
                        Some(function) => function.relocations.push(Relocation {
                            offset: at - function.start,
                            symbol,
                            kind,
                        }),
                        None => return Err(format!("a relocation at {at:#x} is in no function")),
                    }
                }
            }
        }
    }

    Ok(Image {
        text,
        functions,
        data: Data {
            bytes: data,
            align,
            symbols: objects,
            undefined,
            relocations: data_relocations,
        },
        unwind: Vec::new(),
        lines: Vec::new(),
        // A Cranelift object carries no DWARF this compiler wrote: no line table, no described objects, and
        // no functions with frame-resident locals.
        globals: Vec::new(),
        functions_debug: Vec::new(),
    })
}

/// Whether `section` is the code section, which is what makes a symbol a function.
fn is_text_section<'a>(file: &CoffFile<'a>, section: SectionIndex) -> bool {
    file.section_by_index(section)
        .map(|section| section.name().unwrap_or("") == ".text")
        .unwrap_or(false)
}

/// The little-endian eight-byte value at `at`, when the buffer has one there.
fn read_u64(bytes: &[u8], at: usize) -> Option<u64> {
    bytes
        .get(at..at + 8)
        .map(|slice| u64::from_le_bytes(slice.try_into().unwrap()))
}
