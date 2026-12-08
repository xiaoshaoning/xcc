//! Running what the back end made, without a linker.
//!
//! The object writer and the JIT want the same thing from the encoder - sections and a list of
//! places that name a symbol - and differ only in who fills those places in. A linker does it in a
//! file the operating system loads later; this does it in memory the process can already jump to.
//!
//! Two sections, one allocation: `.text` at the start, `.data` after it, aligned. Every relocation
//! is resolved before the memory is made executable, so the region is never writable *and*
//! executable at once.

use super::coff::{self, Image};
use super::{lower, NotYet};
use crate::cir::Module;
use crate::intern::Interner;

/// What a loaded translation unit is: executable memory, and where each of its names landed.
pub(crate) struct Loaded {
    /// The allocation: `.text` at offset zero, then `.data`, then the unwinder's `.xdata` and
    /// `.pdata` - all in one range because `.pdata` names addresses relative to its start.
    memory: *mut u8,
    /// Where this unit's frame table starts, or null when it registered none.
    ///
    /// It is held so that `Drop` can *delete* the table: a registration left behind names memory
    /// that has been released, and the next exception anywhere in the process would read it.
    frame_table: *mut u8,
    /// The names this unit defines, and where they are in the allocation.
    symbols: Vec<(String, usize)>,
}

// SAFETY: the memory is owned by this value and freed once; nothing else in the process has its
// address until `address` is called, and the code in it does not hold Rust references.
#[allow(unsafe_code)]
unsafe impl Send for Loaded {}

impl Loaded {
    /// The **address** of a name this unit defines: its offset added to where the allocation landed.
    /// The offset alone is what the relocations are written in terms of, and using it as an address
    /// is a jump to somewhere inside the first pages of the process - which is how this was found.
    pub(crate) fn address(&self, name: &str) -> Option<usize> {
        self.symbols
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, offset)| self.memory as usize + offset)
    }

    /// Where a name sits *within* the allocation, which is what a relocation inside it wants.
    fn offset(&self, name: &str) -> Option<usize> {
        self.symbols
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, offset)| *offset)
    }
}

#[allow(unsafe_code)]
impl Drop for Loaded {
    fn drop(&mut self) {
        // Before the memory goes: the unwinder must stop being told about a table that is about to
        // be unmapped.
        #[allow(unsafe_code)]
        if !self.frame_table.is_null() {
            unsafe {
                RtlDeleteFunctionTable(self.frame_table);
            }
        }
        if !self.memory.is_null() {
            // SAFETY: the pointer came from `VirtualAlloc` with this size and is released once.
            unsafe {
                VirtualFree(self.memory.cast(), 0, MEM_RELEASE);
            }
        }
    }
}

/// `size` bytes of read-write memory within a `REL32` of `near`, or null.
///
/// `VirtualAlloc` honours an address hint when the range is free, so the hint walks outwards in
/// sixteen-megabyte steps - a hundred and twenty-eight of them is two gigabytes, the whole reach of
/// the call this back end emits - and the first one granted wins.
#[allow(unsafe_code)]
fn allocate_near(size: usize, near: usize) -> *mut u8 {
    const STEP: usize = 0x100_0000;
    const REACH: usize = 0x7000_0000; // well inside two gigabytes, leaving room for the image
    for step in 0..(REACH / STEP) {
        for direction in [1usize, usize::MAX] {
            let offset = step.wrapping_mul(STEP).wrapping_mul(direction);
            let hint = near.wrapping_add(offset);
            // SAFETY: a hint the allocator may ignore; the result is checked before use.
            let memory = unsafe {
                VirtualAlloc(
                    hint as *mut u8,
                    size,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                )
            };
            if !memory.is_null() {
                return memory;
            }
        }
    }
    std::ptr::null_mut()
}

#[link(name = "kernel32")]
extern "system" {
    fn VirtualAlloc(address: *mut u8, size: usize, allocation: u32, protect: u32) -> *mut u8;
    fn VirtualFree(address: *mut u8, size: usize, free_type: u32) -> i32;
    fn VirtualProtect(address: *mut u8, size: usize, protect: u32, previous: *mut u32) -> i32;
    /// The unwinder's own register: `RtlAddFunctionTable(table, count, base)` takes the entries and
    /// the base their image-relative addresses are measured from.
    fn RtlAddFunctionTable(table: *const u8, count: u32, base: *const u8) -> u8;
    /// The undo, so that a unit which is released stops being described to the unwinder.
    fn RtlDeleteFunctionTable(table: *mut u8) -> u8;
}

/// One page of memory, which has one protection for everything in it.
const PAGE: usize = 0x1000;
const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_READWRITE: u32 = 0x04;
const PAGE_EXECUTE_READ: u32 = 0x20;

/// Load a translation unit: allocate, copy, resolve every relocation, then make it executable.
///
/// `resolve` answers where a name this unit does not define lives - a C runtime function, a host's
/// symbol, or a name an earlier unit loaded. The two sections are filled in one allocation, so a
/// The bytes of one thunk: `jmp qword ptr [rip+0]` and the address after it - fourteen bytes that
/// touch no register, which is why the shape was chosen over `mov rax, imm64; jmp rax`.
const THUNK_SIZE: usize = 14;

/// Whether a `rel32` written at `next` (the byte after the four) can name `target`.
fn fits_in_rel32(target: usize, next: usize) -> bool {
    let relative = (target as isize) - (next as isize);
    i32::try_from(relative).is_ok()
}

/// Write one thunk: `FF 25 00 00 00 00` (`jmp [rip+0]`) followed by the eight-byte address.
///
/// # Safety
/// `at` must be inside the loader's allocation with `THUNK_SIZE` bytes of room.
#[allow(unsafe_code)]
unsafe fn write_thunk(at: *mut u8, target: usize) {
    unsafe {
        std::ptr::copy_nonoverlapping([0xFFu8, 0x25, 0, 0, 0, 0].as_ptr(), at, 6);
        std::ptr::write_unaligned(at.add(6).cast::<u64>(), target as u64);
    }
}

/// `REL32` from the code to an object here is a subtraction and an absolute address in the data
/// section is an addition.
#[allow(unsafe_code)]
pub(crate) fn load(
    module: &Module,
    names: &Interner,
    resolve: &dyn Fn(&str) -> Option<usize>,
    near: usize,
) -> Result<Loaded, NotYet> {
    let functions = lower::lower(module, names)?;
    let data = super::data_section(module)?;
    // The allocations are what `--explain` reads, and a JIT'ed image has nobody to show them to.
    // A JIT image has no file to put debug information in, and no debugger to read it.
    let assembled = coff::assemble(&functions, data, &[]);
    let image = assembled.image;
    let Image {
        text,
        functions,
        data,
        unwind,
        // A JIT'ed image has no file to put a line table in; the symbols and the lines are the
        // *object* writer's business.
        lines: _,
        globals: _,
        functions_debug: _,
    } = image;
    // The unwinder's tables go into the same allocation as the code, for one reason: `.pdata` holds
    // *image-relative* addresses, so `RtlAddFunctionTable` reads them against this base and every
    // entry must be inside it. `unwind_layout` is the same function the object writer uses, so the
    // two cannot lay the tables out differently.
    let unwinder = coff::unwind_layout(&unwind);
    // The data section starts at the next *page*: the two are protected differently - code is
    // executable and read-only, data is writable and not executable - and a page has one protection
    // for everything in it. Sixteen bytes would do for alignment; four kilobytes is what keeps
    // `static int n; n++` from faulting on the page holding the code that ran it.
    // **A stub for every name the code may have to reach from far away.** A `call` is `E8 rel32` and
    // reaches two gigabytes either way; a JIT's image is placed near *one* symbol, and the others are
    // wherever they are - a Rust host function in the test binary sits twelve gigabytes from
    // `ucrtbase`, so no single placement reaches both. The image therefore carries a thunk per
    // external name, exactly as the object writer's import table does, and a call that cannot reach
    // its target calls the thunk instead.
    // **One call site, one possible thunk** - not one *name*, one site: `printf` called from five
    // places can need five thunks if none of them can reach it, and reserving per name would have
    // made the reserve a lie that surfaces as "the image needed more" at load time. This is an upper
    // bound rather than a prediction, and the thunks are handed out lazily, one per *target* and only
    // for calls that do not fit, so the region is usually untouched.
    let thunk_slots = functions
        .iter()
        .map(|function| function.relocations.len())
        .sum::<usize>();
    let thunk_start = text.len();
    let data_start = (text.len() + thunk_slots * THUNK_SIZE).div_ceil(PAGE) * PAGE;
    let xdata_start = data_start + data.bytes.len();
    let pdata_start = (xdata_start + unwinder.xdata.len()).div_ceil(8) * 8;
    let size = (pdata_start + unwinder.entries.len() * 12).max(1);

    // **The allocation has to be near what the code calls.** A call this back end emits is
    // `E8 rel32`, which reaches two gigabytes either way, and a region the allocator puts a hundred
    // terabytes from the C runtime cannot reach it: the first version of this loader jumped into
    // nothing for exactly that reason. So the address is hinted, stepping away from a known symbol
    // until Windows grants a range that is in reach.
    let memory = allocate_near(size, near);
    if memory.is_null() {
        return Err(NotYet {
            message: format!("{size} bytes of executable memory"),
            span: module
                .funcs
                .first()
                .map_or_else(|| crate::diag::Span::at(0), |func| func.entry_span()),
        });
    }
    let mut loaded = Loaded {
        memory,
        frame_table: std::ptr::null_mut(),
        symbols: Vec::new(),
    };
    let base = memory as usize;
    // SAFETY: the region was just allocated with this size and is not yet executable.
    unsafe {
        std::ptr::copy_nonoverlapping(text.as_ptr(), memory, text.len());
        std::ptr::copy_nonoverlapping(
            data.bytes.as_ptr(),
            memory.add(data_start),
            data.bytes.len(),
        );
        std::ptr::copy_nonoverlapping(
            unwinder.xdata.as_ptr(),
            memory.add(xdata_start),
            unwinder.xdata.len(),
        );
        // Three words per entry, all of them offsets from this allocation's start: the function's
        // address, its end, and where its description lives in `.xdata`.
        let mut place = memory.add(pdata_start);
        for entry in &unwinder.entries {
            let begin = functions
                .iter()
                .find(|function| function.name == entry.name)
                .map_or(0, |function| function.start);
            for word in [begin, begin + entry.size, xdata_start as u32 + entry.info] {
                std::ptr::write_unaligned(place.cast::<u32>(), word);
                place = place.add(4);
            }
        }
    }
    for function in &functions {
        loaded
            .symbols
            .push((function.name.clone(), function.start as usize));
    }
    for object in &data.symbols {
        loaded
            .symbols
            .push((object.name.clone(), data_start + object.offset as usize));
    }

    // Where a name is, whether it is ours or somebody else's: an address, because the code and the
    // data are wherever the allocator put them.
    let place_of = |name: &str, loaded: &Loaded| -> Option<usize> {
        loaded
            .offset(name)
            .map(|offset| base + offset)
            .or_else(|| resolve(name))
    };

    let mut thunks = 0usize;
    let mut thunks_by_target: std::collections::HashMap<usize, usize> =
        std::collections::HashMap::new();
    for function in &functions {
        for relocation in &function.relocations {
            let Some(target) = place_of(&relocation.symbol, &loaded) else {
                return Err(NotYet {
                    message: format!(
                        "`{}` is not defined here and cannot be resolved: a unit loaded into memory can only call what it has",
                        relocation.symbol
                    ),
                    span: module.funcs.first().map_or_else(
                        || crate::diag::Span::at(0),
                        |func| func.entry_span(),
                    ),
                });
            };
            let place = base + function.start as usize + relocation.offset as usize;
            // **`rel32` is four bytes and the world is bigger than that.** Writing the subtraction
            // as an `i32` and hoping was the bug that made every call into a *host* function fault
            // at level 2: a host function twelve gigabytes from the runtime does not fit, and the
            // truncated displacement pointed into no page at all. A target that does not fit gets a
            // thunk, which is what a linker does with the same problem.
            let mut target = target;
            let next = place + 4;
            if !fits_in_rel32(target, next) {
                // One thunk per **target**, reused by every call that needs it: two calls to the
                // same far function are one hop, not two.
                let thunk = match thunks_by_target.get(&target).copied() {
                    Some(thunk) => thunk,
                    None => {
                        let thunk = base + thunk_start + thunks * THUNK_SIZE;
                        let slot = thunks;
                        thunks += 1;
                        debug_assert!(
                            slot < thunk_slots,
                            "the reservation counted every call site, so it cannot be exceeded"
                        );
                        // SAFETY: the thunk is inside the allocation, in the region reserved for it,
                        // and `THUNK_SIZE` bytes wide.
                        unsafe {
                            write_thunk(thunk as *mut u8, target);
                        }
                        thunks_by_target.insert(target, thunk);
                        thunk
                    }
                };
                target = thunk;
            }
            let relative = (target as isize) - (next as isize);
            // SAFETY: `place` is inside the text we just copied, and four bytes wide, which is what
            // `REL32` names.
            unsafe {
                std::ptr::write_unaligned(place as *mut i32, relative as i32);
            }
        }
    }
    for relocation in &data.relocations {
        let Some(target) = place_of(&relocation.symbol, &loaded) else {
            return Err(NotYet {
                message: format!(
                    "`{}` is not defined here and cannot be resolved: an address in the data section has to point somewhere",
                    relocation.symbol
                ),
                span: module.funcs.first().map_or_else(
                    || crate::diag::Span::at(0),
                    |func| func.entry_span(),
                ),
            });
        };
        let place = base + data_start + relocation.offset as usize;
        // `ADDR64` means `symbol + addend`, and the addend is whatever the field already holds -
        // zero today, because the front end only writes plain addresses, and added rather than
        // overwritten so that an address *plus an offset* cannot become a silent wrong answer later.
        // SAFETY: the place is inside the data we just copied, and eight bytes wide, which is what
        // `ADDR64` names.
        unsafe {
            let addend = std::ptr::read_unaligned(place as *const u64);
            std::ptr::write_unaligned(place as *mut u64, target as u64 + addend);
        }
    }

    let mut previous = 0u32;
    let span = module
        .funcs
        .first()
        .map_or_else(|| crate::diag::Span::at(0), |func| func.entry_span());
    // SAFETY: both ranges are inside the allocation, fully written, and each is given the protection
    // its contents need: code that may run, data that may be written.
    let code = unsafe {
        VirtualProtect(
            memory,
            data_start,
            PAGE_EXECUTE_READ,
            &mut previous as *mut u32,
        )
    };
    let data_ok = data.bytes.is_empty()
        || unsafe {
            VirtualProtect(
                memory.add(data_start),
                size - data_start,
                PAGE_READWRITE,
                &mut previous as *mut u32,
            )
        } != 0;
    if code == 0 || !data_ok {
        return Err(NotYet {
            message: String::from("the loaded code could not be made executable"),
            span,
        });
    }
    // The frame table, so that a `longjmp` or an exception crossing this code can walk it. Without
    // this, the unwinder sees functions it knows nothing about - which is what made a `longjmp` from
    // a compiled function fault rather than jump.
    if !unwinder.entries.is_empty() {
        #[allow(unsafe_code)]
        let added = unsafe {
            RtlAddFunctionTable(
                memory.add(pdata_start),
                unwinder.entries.len() as u32,
                memory,
            )
        };
        if added == 0 {
            return Err(NotYet {
                message: String::from("the frame table could not be registered with the unwinder"),
                span,
            });
        }
        // SAFETY: `pdata_start` is inside the allocation, as every offset here is.
        loaded.frame_table = unsafe { memory.add(pdata_start) };
    }
    Ok(loaded)
}
