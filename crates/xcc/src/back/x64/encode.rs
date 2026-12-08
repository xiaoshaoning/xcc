//! The assembler: machine operations with their virtual registers resolved to a closed set of
//! x86-64 encodings.
//!
//! Two things worth knowing before reading it:
//!
//! - **The frame is a byte offset from `rsp`, and `rsp` never moves after the prologue but for the
//!   pushes.** Shadow space first (the callee writes there), then the callee-saved *floating-point*
//!   registers this function keeps, then the lowering's frame, then spill slots; the callee-saved
//!   integer registers are `push`ed above all of it, which is why they need no address. A `ret`
//!   undoes exactly that; there is no `rbp`.
//!
//! - **Call arguments are moved, never staged.** No argument's value can be in the register another
//!   argument needs, because a function that calls anything allocates only callee-saved registers -
//!   so the moves are independent and the staging area the layout used to reserve is gone.
//! - **Scratch registers are the calling convention's, not the allocator's.** `rax`, `rcx`, `rdx`,
//!   `r10` and `r11` hold nothing that must survive an operation, so an operation may use one as
//!   room to work. Only the seven allocated registers ever hold a value across operations, and a
//!   call cannot destroy them. An operation computes in the destination's own register when an
//!   operand is already there - which the allocator arranges often, by coalescing - so the scratch
//!   registers are needed only for operands that live in memory and for the shapes x86 fixes
//!   (`cl` for a shift count, `rax` and `rdx` for a division).
//!
//! The ceiling this slice has: a frame larger than a page does not probe the stack, so a function
//! with a very large frame could skip past the guard page. Cranelift's back end emits the probe
//! (ADR-005); this one will when the slice grows a frame that large.

use super::regalloc::{Allocation, Location, Reg};
use super::{BinOp, BlockTerm, MachineFunction, Op, Operand, VReg};
use crate::cir::Segment;
use crate::diag::Span;

/// Whether an operation gives the same answer with its operands swapped, which is what lets the
/// destination's register hold either one.
fn commutative(op: BinOp) -> bool {
    matches!(
        op,
        BinOp::Add | BinOp::Mul | BinOp::And | BinOp::Or | BinOp::Xor
    )
}

/// A place in the text that names a symbol, which the object file resolves.
#[derive(Debug)]
pub(crate) struct Relocation {
    /// Where in the text the field is.
    pub offset: u32,
    /// The symbol it points at.
    pub symbol: String,
    /// How many bytes the field is and how it is filled. This encoder writes only
    /// [`RelocKind::Rel32`]; a COFF object from Cranelift also carries eight-byte absolute
    /// addresses inside `.text` - a function's address taken into a register - which is the one new
    /// shape linking learned when the second back end became linkable.
    pub kind: RelocKind,
}

/// How a text relocation is patched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RelocKind {
    /// `IMAGE_REL_AMD64_REL32`: a signed displacement from the byte after the field.
    Rel32,
    /// `IMAGE_REL_AMD64_ADDR64`: an eight-byte absolute address, which Windows must relocate.
    Abs64,
}

/// What one function became.
#[derive(Debug)]
pub(crate) struct Encoded {
    /// The machine code.
    pub code: Vec<u8>,
    /// The places that need a symbol to finish them.
    pub relocations: Vec<Relocation>,
    /// What the prologue did, for the unwinder. `None` when it did nothing at all: the unwinder reads
    /// a function with no `.pdata` entry as a leaf, which is what a function with no prologue is.
    pub unwind: Option<Unwind>,
    /// Where each operation begins, from the function's first byte, and the line it was written on.
    /// The image turns these into a map a crash address can be looked up against.
    pub lines: Vec<(u32, Span)>,
    /// Where the frame's local area starts, as an offset from `rsp`: the number a local's debug location is
    /// relative to, and the same one `Op::LoadLocal` adds to a slot's own offset (`M11.4b`).
    pub body_base: i32,
}

/// `UWOP_PUSH_NONVOL`: `push r64`.
pub(crate) const UWOP_PUSH_NONVOL: u8 = 0;
/// **Why a register-to-register copy exists**, so that a count of them says which fix would remove them.
///
/// The census (`M209`) counts copies in a disassembly and cannot say why each is there; the encoder can, so
/// the reason travels with the copy rather than being guessed from its neighbours (`M210`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(not(debug_assertions), allow(dead_code))]
pub(crate) enum CopyReason {
    /// The lowering asked for a copy: `Op::Canonical`, a conversion or a re-typed move.
    Lowering,
    /// A register the instruction set fixes, or an argument arriving in its ABI register.
    Fixed,
    /// An operation whose destination was not given its left operand's register.
    Uncoalesced,
    /// A value going to its home: a spill slot, or a result into the register it was given.
    Home,
    /// The frame pointer, a stack probe, or a stack allocation's bookkeeping.
    Frame,
}

static COPIES: [std::sync::atomic::AtomicU64; 5] = [
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
    std::sync::atomic::AtomicU64::new(0),
];

/// Print the accumulator, if the environment asked for it.
pub fn report_copies() {
    use std::sync::atomic::Ordering::Relaxed;
    if std::env::var("XCC_COPIES").is_err() {
        return;
    }
    if !crate::allocations::instruments_counted() {
        eprintln!("COPIES not counted in a release build");
        return;
    }
    let names = ["lowering", "fixed", "uncoalesced", "home", "frame"];
    let mut total = 0;
    for (index, name) in names.iter().enumerate() {
        let count = COPIES[index].load(Relaxed);
        total += count;
        eprintln!("COPIES {name} {count}");
    }
    eprintln!("COPIES every {total}");
}

/// A page: the unit Windows commits a thread's stack in, and how far a probe walks at a time.
const PAGE: i32 = 0x1000;

/// `UWOP_ALLOC_LARGE`: `sub rsp, imm`.
pub(crate) const UWOP_ALLOC_LARGE: u8 = 1;
/// `UWOP_ALLOC_SMALL`: `sub rsp, imm` of at most 128 bytes.
pub(crate) const UWOP_ALLOC_SMALL: u8 = 2;
/// `UWOP_SAVE_XMM128`: sixteen bytes of an XMM register stored into the frame.
pub(crate) const UWOP_SAVE_XMM128: u8 = 8;
/// `UWOP_SET_FPREG`: `mov rbp, rsp`, which tells the unwinder the frame is addressed from a register
/// and no longer from `rsp`. Its `op_info` is unused; the register and the offset live in the
/// `UNWIND_INFO` header.
pub(crate) const UWOP_SET_FPREG: u8 = 3;

/// One operation the prologue performed, described the way the unwinder needs to read it: PE/COFF's
/// `UNWIND_CODE`, plus the extra slot some operations take.
///
/// Recorded *as the prologue emits*, never recomputed: a second function that worked out what the
/// prologue had done would have to agree with the encoder about the length of every instruction, and
/// the day it did not would be a crashed unwinder rather than a failing test.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UnwindCode {
    /// The offset of the *end* of the instruction that did it, from the function's start.
    pub at: u8,
    /// Which `UWOP_*`.
    pub operation: u8,
    /// The `op_info` field: a register number, or a size in eight-byte units.
    pub info: u8,
    /// The extra slot the operation takes: a size, or an `xmm` save's offset in sixteen-byte units.
    pub extra: Option<u32>,
}

/// A prologue, described for the unwinder: its length, and every operation in it.
#[derive(Debug, Clone)]
pub(crate) struct Unwind {
    /// How many bytes the prologue is.
    pub prologue: u8,
    /// The register the frame is addressed from, when the function set one - `UNWIND_INFO`'s
    /// `FrameRegister`. A function whose `rsp` never moves again after the prologue does not need
    /// one, and says `None`; a function with a variable-length array or an `alloca` does, because the
    /// unwinder has to know which register to remember when it cannot add back a fixed amount.
    pub frame_register: Option<u8>,
    /// The operations, in the order the prologue performed them.
    pub codes: Vec<UnwindCode>,
}

/// The two XMM registers the encoder uses as scratch for floating-point operands; nothing is
/// allocated from them.
const FLOAT_SCRATCH: Reg = Reg(0);
/// Where a spilled floating-point *result* is computed before it is stored: a third register, because
/// an operation with two spilled operands has spent the scratch pair and would otherwise compute its
/// answer in a register it still has to read.
const FLOAT_RESULT: Reg = Reg(2);
const FLOAT_SECOND: Reg = Reg(1);

/// What a floating-point move is doing, which decides its opcode and its direction.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Move {
    /// Register to register: a copy that keeps every bit.
    Register,
    /// Memory to register.
    Load,
    /// Register to memory.
    Store,
    /// Sixteen bytes from memory into a register wherever they are: `movups`, which asks for no
    /// alignment, because a save slot sits wherever the general saves left room.
    LoadUnaligned,
    /// The same the other way.
    StoreUnaligned,
}

/// Where a call argument goes: a register of its class, or the caller's outgoing slots.
#[derive(Debug, Clone, Copy)]
enum Target {
    /// A general-purpose register.
    Integer(Reg),
    /// An XMM register.
    Float(Reg),
    /// A stack slot, at this offset from `rsp`.
    Stack(i32),
}

/// Encode one function.
pub(crate) fn function(func: &MachineFunction, allocation: &Allocation) -> Encoded {
    // An `i32` frame is what the prologue can subtract, and the front end's token budget bounds the
    // argument count long before that: a call site cannot spend more tokens than the whole source.
    let outgoing_base = 32;
    let outgoing_bytes = func.outgoing_slots as i32 * 8;
    // The integer registers a function keeps are *pushed*, not stored into slots: `push rbx` is one
    // byte where `mov [rsp+disp8], rbx` is five, and the pop restores it without an address. They sit
    // in the eight bytes each that the frame still reserves for them, at the top of it, which is where
    // pushes put things - so the layout keeps its shape and nothing addresses them.
    let pushed = 8 * allocation.saved.len() as i32;
    // Sixteen-byte aligned, because `UWOP_SAVE_XMM128` names the save offset in units of sixteen: a
    // save at 8 mod 16 would need the far form, which takes two slots - and an unwind table that
    // describes the wrong bytes is a crash in the unwinder, not a wrong number. An odd outgoing slot
    // count costs at most eight bytes here.
    let saved_float_base = (outgoing_base + outgoing_bytes + 15) / 16 * 16;
    // Rounded up to sixteen: `_Alignas(16)` on a local is only true if the frame's own base is
    // sixteen-aligned, and `saved_float_base` sits after an odd number of eight-byte pushes as often
    // as an even one. The cost is at most eight bytes of frame in a function that has saves.
    let body_base = (saved_float_base + allocation.saved_floats.len() as i32 * 16 + 15) / 16 * 16;
    let spill_base = body_base + func.frame_bytes;
    // The frame ends where the spills do: the staging area this used to hold - eight slots, for four
    // integer arguments and four floating ones - was for a case that cannot occur (see
    // `place_arguments`).
    let raw = spill_base + allocation.spill_bytes;
    // Everything `rsp` is moved for, named: a call's shadow space and outgoing slots, a value that did
    // not fit in a register, a block parameter, a variable whose address escapes, and a callee-saved
    // floating-point register this function had to keep - the integer ones are pushed and counted
    // separately. A function with none of them has no frame - no `sub rsp`, no `add rsp` - which is
    // fourteen bytes of every such function. A function with no call has no outgoing slots by
    // construction, since the count comes from call sites.
    let frameless = !func.makes_call
        && allocation.spill_bytes == 0
        && func.frame_bytes == 0
        && allocation.saved.is_empty()
        && allocation.saved_floats.is_empty();
    // Otherwise, eight extra bytes so that `rsp` is 16-byte aligned inside the function, which is
    // what a call requires: it is 8-aligned on entry, and an odd multiple of eight puts it right.
    // The pushes sit *above* everything the body uses, not beside it: the body grows up from `rsp` and
    // the pushed registers end where `rsp` began, so the total the prologue moves is the two added
    // together, rounded so that `rsp` stays 16-byte aligned inside the function. Adding is what makes
    // the pushed area and the body disjoint; taking the larger of the two looked right and put a
    // function's locals on top of its saved registers the moment the body grew past the pushes - a
    // fault that 64 bytes of now-removed padding had been hiding.
    let frame = if frameless {
        0
    } else {
        (raw + pushed + 15) / 16 * 16 + 8
    };

    let mut encoder = Encoder {
        lines: Vec::new(),
        code: Vec::new(),
        relocations: Vec::new(),
        fixups: Vec::new(),
        labels: Vec::new(),
        allocation,
        #[cfg(debug_assertions)]
        operands: Vec::new(),
        #[cfg(debug_assertions)]
        encoded: String::new(),
        body_base,
        spill_base,
        outgoing_base,
        outgoing_bytes,
        saved_float_base,
        epilogue: func.blocks.len(),
        scratch: func.registers().scratch,
        classes: &func.classes,
        scratches: Vec::new(),
        unwind: Vec::new(),
        frame,
        frame_pointer: func.dynamic_stack,
        makes_call: func.makes_call,
    };
    let prologue_started = encoder.code.len();
    encoder.prologue(func.variadic);
    // The prologue's own length, which the unwinder reads to know how far into the function the
    // instructions it describes reach.
    let prologue = (encoder.code.len() - prologue_started) as u8;
    let last = func.blocks.len().saturating_sub(1);
    for (index, block) in func.blocks.iter().enumerate() {
        encoder.label(index);
        for (index, op) in block.ops.iter().enumerate() {
            // The offset *before* the operation is its address: `code.len()` is where the next byte
            // goes, and an operation that emits nothing - a label, a marker - is a line entry with
            // the same address as the one after it, which a lookup resolves to the later one.
            let at = encoder.code.len() as u32;
            encoder.op(op);
            encoder.lines.push((at, block.spans[index]));
        }
        // A terminator reads registers too, and the check in `read` asks the *operation* what it
        // declared - so the terminator has to be the thing being asked, not the last instruction.
        // The first version of this guard did not, and reported a `Call` "reading its own
        // destination" three times over: the branch after it was reading the call's result, which is
        // exactly right and was being blamed on the call.
        #[cfg(debug_assertions)]
        {
            encoder.operands = block.term.operands();
            encoder.encoded = format!("{:?}", block.term);
        }
        match &block.term {
            BlockTerm::Return(value) => {
                if let Some(value) = value {
                    // A float goes back in `xmm0` and an integer in `rax`.
                    if encoder.class_of(*value) == super::Class::Float {
                        let register = encoder.read_float(*value);
                        encoder.float_move(
                            super::FLOAT_ARGUMENTS[0],
                            register,
                            0,
                            8,
                            Move::Register,
                        );
                    } else {
                        let register = encoder.read(*value);
                        encoder.mov_reg(Reg::RAX, register, CopyReason::Fixed);
                    }
                    encoder.release();
                }
                // The last block is followed by the epilogue: jumping there is jumping to the
                // next instruction.
                if index != last {
                    let epilogue = encoder.epilogue;
                    encoder.jump(epilogue);
                }
            }
            BlockTerm::Jump(target) => {
                // A jump to the block that comes next is the fall-through, which is free.
                if *target != index + 1 {
                    encoder.jump(*target);
                }
            }
            BlockTerm::Branch {
                condition,
                then,
                otherwise,
            } => {
                let register = encoder.read(*condition);
                encoder.cmp_zero(register);
                encoder.release();
                encoder.branch_either(5, 4, *then, *otherwise, index);
            }
            BlockTerm::BranchCompare {
                op,
                left,
                right,
                size,
                signed,
                then,
                otherwise,
            } => {
                encoder.compare_flags(*left, *right, *size);
                encoder.release();
                let taken = condition_code(*op, *signed);
                // The inverse of a condition code is its low bit: the sixteen of them are eight
                // pairs, `e`/`ne`, `b`/`ae`, `be`/`a`, and so on.
                encoder.branch_either(taken, taken ^ 1, *then, *otherwise, index);
            }
            BlockTerm::Unreachable => encoder.bytes(&[0x0F, 0x0B]), // ud2
        }
    }
    // One epilogue, reached by every return: seven copies of the same five instructions would be
    // seven copies of the same five instructions.
    encoder.label(func.blocks.len());
    encoder.epilogue();
    encoder.patch();
    let unwind = if encoder.unwind.is_empty() {
        None
    } else {
        Some(Unwind {
            prologue,
            frame_register: encoder.frame_pointer.then_some(Reg::RBP.0),
            codes: encoder.unwind,
        })
    };
    Encoded {
        lines: encoder.lines,
        code: encoder.code,
        relocations: encoder.relocations,
        unwind,
        body_base: encoder.body_base,
    }
}

/// A site whose four-byte displacement is filled in once every label's position is known.
struct Fixup {
    /// Where the displacement starts in the code.
    at: usize,
    /// Which label it points at.
    label: usize,
}

struct Encoder<'a> {
    code: Vec<u8>,
    relocations: Vec<Relocation>,
    fixups: Vec<Fixup>,
    labels: Vec<Option<usize>>,
    /// Where each operation began, and the line it came from.
    lines: Vec<(u32, Span)>,
    allocation: &'a Allocation,
    /// The operation being encoded and the registers it *declared* it reads, so `read` can check
    /// itself against what the operation said. An operand left out of `Op::operands` ends its live
    /// range at the instruction, so the allocator may hand its register to the destination - the
    /// instruction then reads from wherever the destination landed. Five times in this back end, and
    /// every time found by reading code rather than by a test.
    ///
    /// **Both this and `encoded` exist only for that assertion.** They were filled in every build -
    /// a `Vec` and a `String` per operation, in release, for a check that is compiled out of release -
    /// and the first comment here claimed otherwise, which is this project's most-repeated defect:
    /// a comment describing a check the code does not make (`M199`).
    #[cfg(debug_assertions)]
    operands: Vec<VReg>,
    /// The same operation, printed, so a failure says which one lied.
    #[cfg(debug_assertions)]
    encoded: String,
    /// Where the outgoing argument slots start, from `rsp`: above the shadow space, where a callee
    /// reads its fifth argument.
    outgoing_base: i32,
    /// How many bytes the widest call in this function pushes above the shadow space.
    outgoing_bytes: i32,

    /// Where the saved XMM registers start, from `rsp`: after those, sixteen bytes each.
    saved_float_base: i32,
    /// Where the lowering's frame starts, from `rsp`: after the shadow space and the saved
    /// registers. Meaningful whether or not the function has a frame, because a frame of nothing puts
    /// it where the shadow space ends.
    body_base: i32,
    /// Where spill slots start, from `rsp`; no spills, no references.
    spill_base: i32,
    /// Which label the epilogue is at.
    epilogue: usize,
    /// The scratch registers an operation may clobber, which belong to the function.
    scratch: [Reg; 2],
    /// Which register file each value belongs to, from the lowering.
    classes: &'a [super::Class],
    /// The scratch registers the operation being encoded is holding.
    scratches: Vec<Reg>,
    /// What the prologue did, recorded as it does it: see [`Unwind`].
    unwind: Vec<UnwindCode>,
    /// How far `rsp` is below its value on entry: the frame's own bytes plus the bytes the pushes
    /// moved. **Every offset in the function is measured from there**, which is why the offsets use
    /// this number and the `sub`/`add rsp` use it minus the pushes - the two add up to the same place.
    frame: i32,
    /// Whether the frame is addressed from `rbp` instead of from `rsp`. Only a function that moves
    /// `rsp` in its body needs it - a variable-length array or an `alloca` - and it costs two
    /// instructions: `mov rbp, rsp` in the prologue, `mov rsp, rbp` before the epilogue.
    frame_pointer: bool,
    /// Whether the function calls anything, from the machine function: the probe a stack
    /// allocation emits is one, and this is what the assertion above reads.
    makes_call: bool,
}

impl Encoder<'_> {
    // ---------------------------------------------------------------- frame

    fn prologue(&mut self, variadic: bool) {
        // The pushes come first, so they are outside the frame and need no address: the subtraction
        // is `frame` shorter instead, which is exactly what the layout reserved for them.
        // `rbp` is saved first when this function addresses its frame from it, so it is popped last:
        // the pushes are outside the frame either way, and `pushed()` counts it like any other.
        if self.frame_pointer {
            self.push(Reg::RBP);
            self.record_unwind(UWOP_PUSH_NONVOL, Reg::RBP.0, None);
        }
        let saved = self.allocation.saved.clone();
        for register in &saved {
            self.push(*register);
            self.record_unwind(UWOP_PUSH_NONVOL, register.0, None);
        }
        // What is left to subtract after the pushes have moved `rsp` by their own bytes.
        let remaining = self.frame - self.pushed();
        if remaining != 0 {
            if remaining > PAGE {
                // Windows commits a thread's stack one page at a time, as each access reaches the
                // single guard page below it. One `sub rsp` of a whole large frame steps *over* that
                // page, and the first write past it is an access violation instead of a fault the
                // kernel can grow through: `char a[65536]` in one function crashed, and so did lz4's
                // streaming decoder. So the frame is taken a page at a time, in order, touching each.
                self.probe_and_allocate(remaining);
            } else {
                self.sub_rsp(remaining);
            }
            // `ALLOC_SMALL` names up to 128 bytes in the `op_info` field, in eight-byte units and off
            // by one; `ALLOC_LARGE` takes a slot instead, and a second slot when the size is not a
            // multiple of eight or does not fit sixteen bits of units.
            let units = remaining / 8;
            if remaining % 8 == 0 && units <= 0xFFFF && remaining <= 128 {
                self.record_unwind(UWOP_ALLOC_SMALL, (units - 1) as u8, None);
            } else if remaining % 8 == 0 && units <= 0xFFFF {
                self.record_unwind(UWOP_ALLOC_LARGE, 0, Some(units as u32));
            } else {
                self.record_unwind(UWOP_ALLOC_LARGE, 1, Some(remaining as u32));
            }
        }
        if self.frame_pointer {
            // `rbp` takes the value `rsp` has now, which is the byte every frame offset is measured
            // from - so `[rbp+off]` and `[rsp+off]` name the same location, and the offsets in this
            // file did not have to change. What changes is that `rsp` may move again: a
            // variable-length array's `sub rsp` leaves the frame where it was.
            self.mov_reg(Reg::RBP, Reg::RSP, CopyReason::Frame);
            // The unwinder reads this as "the frame pointer is `rbp`, and it points at offset zero of
            // the frame". Without it, a stack walk from inside a body that moved `rsp` would add back
            // only the prologue's amount and land in the wrong place.
            self.record_unwind(UWOP_SET_FPREG, 0, None);
        }
        if variadic {
            // Win64's home area, which is where `va_start` points: the caller reserved it, and a
            // variadic callee is the only function that has to fill it in. Four integer registers and
            // the stack arguments after them are contiguous from here.
            for (index, register) in super::ARGUMENT_REGISTERS.iter().enumerate() {
                let offset = self.frame + 8 + 8 * index as i32;
                self.mov_memory_from_reg(offset, *register);
            }
        }
        let saved_floats = self.allocation.saved_floats.clone();
        for (index, register) in saved_floats.iter().enumerate() {
            let offset = self.saved_float_base + index as i32 * 16;
            self.float_move(*register, self.base(), offset, 16, Move::StoreUnaligned);
            // Sixteen bytes of an `xmm`, named in units of sixteen - which the aligned base above
            // makes exact, so the far form (two slots, for an offset past a megabyte) never applies.
            self.record_unwind(UWOP_SAVE_XMM128, register.0, Some((offset / 16) as u32));
        }
    }

    /// Record what the instruction just emitted did, so the unwinder can be told. The offset is the
    /// *end* of the instruction, which is the only thing the encoder knows once it has written it.
    fn record_unwind(&mut self, operation: u8, info: u8, extra: Option<u32>) {
        // The offset is one byte of a two-byte record, and a prologue longer than 255 bytes is one
        // nobody wrote: eight pushes, one subtraction, and ten float saves.
        debug_assert!(
            self.code.len() <= usize::from(u8::MAX),
            "the prologue outgrew its record"
        );
        self.unwind.push(UnwindCode {
            at: self.code.len() as u8,
            operation,
            info,
            extra,
        });
    }

    fn epilogue(&mut self) {
        if self.frame_pointer {
            // Whatever the body allocated, the frame is where `rbp` says it is - which is what makes
            // the rest of this function readable from `rsp` again.
            self.mov_reg(Reg::RSP, Reg::RBP, CopyReason::Frame);
        }
        let saved_floats = self.allocation.saved_floats.clone();
        for (index, register) in saved_floats.iter().enumerate() {
            let offset = self.saved_float_base + index as i32 * 16;
            self.float_move(*register, self.base(), offset, 16, Move::LoadUnaligned);
        }
        let remaining = self.frame - self.pushed();
        if remaining != 0 {
            self.add_rsp(remaining);
        }
        // Popped in the reverse of the order they were pushed, which is all the addressing they need.
        let saved = self.allocation.saved.clone();
        for register in saved.iter().rev() {
            self.pop(*register);
        }
        if self.frame_pointer {
            self.pop(Reg::RBP);
        }
        self.byte(0xC3); // ret
    }

    // ---------------------------------------------------------------- operations

    fn op(&mut self, op: &Op) {
        // **The debug check's own list, and only in a debug build**: collecting it in release would be
        // a `Vec` and a `String` per operation for a check that does not exist there.
        #[cfg(debug_assertions)]
        {
            let mut declared = Vec::new();
            op.each_operand(|value| declared.push(value));
            self.operands = declared;
            self.encoded = format!("{op:?}");
        }
        match op {
            // `mfence`: `0F AE F0`. Three bytes, and the only instruction this compiler emits that
            // touches no register at all - which is why it appears in neither `defined` nor
            // `operands`, and why the allocator cannot get it wrong.
            Op::Fence => {
                self.byte(0x0F);
                self.byte(0xAE);
                self.byte(0xF0);
            }
            Op::Const { dst, value } => {
                let register = self.destination(*dst);
                self.mov_imm(register, *value);
                self.write(*dst, register);
            }
            Op::Incoming {
                dst,
                slot,
                class,
                on_stack,
                size,
                signed,
            } => {
                // The fifth position onwards was pushed by the caller: it sits above the shadow
                // space, with the return address above that, so it is `rsp + frame + 40` here.
                let stack_offset = self.frame + 40 + 8 * i32::from(*slot);
                match (class, on_stack) {
                    (super::Class::Integer, false) => {
                        // Straight into the register (or spill) the value lives in: the argument
                        // arrives in one register and is canonicalised where it is going.
                        let register = self.destination(*dst);
                        self.mov_reg(
                            register,
                            super::ARGUMENT_REGISTERS[usize::from(*slot)],
                            CopyReason::Fixed,
                        );
                        self.canonicalise(register, *size, *signed);
                        self.write(*dst, register);
                    }
                    (super::Class::Integer, true) => {
                        let register = self.destination(*dst);
                        self.mov_reg_from_memory(register, stack_offset);
                        self.canonicalise(register, *size, *signed);
                        self.write(*dst, register);
                    }
                    (super::Class::Float, _) => {
                        let register = self.float_destination(*dst);
                        if *on_stack {
                            self.float_move(register, self.base(), stack_offset, *size, Move::Load);
                        } else {
                            self.float_move(
                                register,
                                super::FLOAT_ARGUMENTS[usize::from(*slot)],
                                0,
                                *size,
                                Move::Register,
                            );
                        }
                        self.write_float(*dst, register);
                    }
                }
            }
            Op::SegmentRead {
                dst,
                segment,
                base,
                offset,
                size,
            } => {
                let base = self.read(*base);
                self.segment_read(*dst, *segment, base, *offset, *size);
                self.release();
            }
            Op::AtomicCas {
                dst,
                pointer,
                expected,
                desired,
                size,
            } => self.atomic_cas(*dst, pointer, expected, desired, *size),
            Op::ThreadAddress { dst, symbol } => {
                self.thread_address(*dst, symbol);
            }
            Op::SymbolAddress { dst, symbol } => {
                // `lea dst, [rip + disp32]`: the displacement is a relocation, because the linker
                // decides where the data section goes.
                let register = self.destination(*dst);
                self.prefix_w(register, Reg(0));
                self.byte(0x8D);
                // mod = 00, r/m = 101 says "relative to the next instruction" with no base register.
                self.byte(((register.0 & 7) << 3) | 0b101);
                self.relocations.push(Relocation {
                    offset: self.code.len() as u32,
                    symbol: symbol.clone(),
                    kind: RelocKind::Rel32,
                });
                self.bytes(&[0, 0, 0, 0]);
                self.write(*dst, register);
            }
            Op::StackMark { dst } => {
                let register = self.destination(*dst);
                self.mov_reg(register, Reg::RSP, CopyReason::Frame);
                self.write(*dst, register);
            }
            Op::StackRestore { mark } => {
                // `mov rsp, mark`. It is a *value* rather than a compile-time amount because the block
                // may have allocated any number of them, and each may be any size.
                let register = self.read(*mark);
                self.mov_reg(Reg::RSP, register, CopyReason::Frame);
                self.release();
            }
            Op::StackAlloc { dst, size } => {
                // The probe is a call, and a call destroys `r8`-`r11`. Nothing here can check that
                // the allocator knew: the values it would have put there are spilled already. So the
                // check is on the *decision* - a function that allocates on the stack must have been
                // told it makes a call - and every variable-length array in the tests runs it. It is
                // the same shape as the thread-local address that taught this lesson at a higher
                // layer, and the same reason a comment is not enough: removing the predicate would
                // leave a latent clobber that no small program provokes.
                debug_assert!(
                    self.makes_call,
                    "a stack allocation calls `__chkstk` and the allocator was not told"
                );
                // The size arrives already rounded up to sixteen - the front end computes it that way
                // because it is the one place that knows the element size - so this is `mov rax, n;
                // call __chkstk; sub rsp, rax; mov dst, rsp`.
                //
                // `__chkstk` is the probe, and it is not optional: Windows commits a thread's stack one
                // page at a time as each access reaches the guard page, and a single `sub rsp, n` of a
                // whole large frame steps *over* that page so the first write faults instead of
                // growing the stack. The constant-size path has probed for years; a run-time size
                // cannot be walked at compile time, so the kernel's own prober does it - with the size
                // in `rax`, which it leaves there, and `rsp` untouched, which is why the subtraction
                // follows the call. Measured before this: a 45 KB variable-length array in codec-2-shaped
                // code faulted, and this is the difference between a working program and a crash.
                let amount = self.read(*size);
                self.mov_reg(Reg::RAX, amount, CopyReason::Frame);
                self.call(&String::from("__chkstk"));
                // `sub rsp, rax`: the size is the register the prober read.
                self.prefix_w(Reg::RAX, Reg::RSP);
                self.byte(0x29);
                self.modrm(3, Reg::RAX.0, Reg::RSP);
                let register = self.destination(*dst);
                self.mov_reg(register, Reg::RSP, CopyReason::Frame);
                self.write(*dst, register);
            }
            Op::LocalAddress { dst, offset } => {
                let register = self.destination(*dst);
                self.lea(register, self.body_base + offset);
                self.write(*dst, register);
            }
            Op::VaStart { dst, skip } => {
                // The caller's home area holds arguments 0 to 3 at `[rsp + frame + 8 ..+]`, and the
                // stack arguments follow at `+40`, so the first unnamed argument is `skip` slots into
                // it and one pointer walks both. This is the whole of Win64's `va_start`.
                let register = self.destination(*dst);
                let offset = self.frame + 8 + 8 * i32::from(*skip);
                self.lea(register, offset);
                self.write(*dst, register);
            }
            Op::VaArg {
                dst,
                list,
                size,
                signed,
                class,
            } => {
                // A load through the list; the front end advances the list itself, so `va_arg` is one
                // instruction and the step is a store the reader can see in the `cir`. A `double` is
                // read from the same eight bytes as anything else: Win64 duplicates a variadic
                // floating-point argument into a general-purpose register for exactly this, so the
                // only difference is which register file the value lands in.
                let address = self.read(*list);
                if *class == super::Class::Float {
                    let register = self.float_destination(*dst);
                    self.float_move(register, address, 0, *size, Move::Load);
                    self.write_float(*dst, register);
                } else {
                    let register = self.destination(*dst);
                    self.load_widened(register, address, 0, *size, *signed);
                    self.write(*dst, register);
                }
                self.release();
            }
            Op::LoadLocal { dst, offset } => {
                // A block parameter's slot holds eight bytes whichever register file the value
                // belongs to, so the move has to be the one that file understands: an integer load
                // would read a double's bits into a general register and lose them.
                let offset = self.body_base + offset;
                if matches!(self.allocation.location(*dst), Location::Float(_)) {
                    let register = self.float_destination(*dst);
                    self.float_move(register, self.base(), offset, 8, Move::Load);
                    self.write_float(*dst, register);
                } else {
                    let register = self.destination(*dst);
                    self.mov_reg_from_memory(register, offset);
                    self.write(*dst, register);
                }
            }
            Op::StoreLocal { offset, src } => {
                let offset = self.body_base + offset;
                if matches!(self.allocation.location(*src), Location::Float(_)) {
                    let register = self.read_float(*src);
                    self.float_move(register, self.base(), offset, 8, Move::Store);
                } else {
                    let register = self.read(*src);
                    self.mov_memory_from_reg(offset, register);
                }
                self.release();
            }
            Op::LoadMemory {
                dst,
                base,
                offset,
                size,
                signed,
            } => {
                let address = self.read(*base);
                let register = self.destination(*dst);
                self.load_widened(register, address, *offset, *size, *signed);
                self.write(*dst, register);
                self.release();
            }
            Op::StoreMemory {
                base,
                offset,
                src,
                size,
            } => {
                let address = self.read(*base);
                let value = self.read(*src);
                self.store_narrowed(address, *offset, value, *size);
                self.release();
            }
            Op::Binary {
                dst,
                op,
                left,
                right,
                size,
                signed,
            } => self.binary(*dst, *op, *left, *right, *size, *signed),
            Op::Shift {
                dst,
                left,
                right,
                right_signed,
                left_shift,
                size,
                signed,
            } => self.shift(
                *dst,
                *left,
                *right,
                *left_shift,
                *right_signed,
                *size,
                *signed,
            ),
            Op::Divide {
                dst,
                left,
                right,
                remainder,
                signed,
                size,
            } => self.divide(*dst, *left, *right, *remainder, *signed, *size),
            Op::Unary {
                dst,
                src,
                negate,
                size,
                signed,
            } => self.unary(*dst, *src, *negate, *size, *signed),
            Op::Compare {
                dst,
                op,
                left,
                right,
                size,
                signed,
            } => self.compare(*dst, *op, *left, *right, *size, *signed),
            Op::FloatBinary {
                dst,
                op,
                left,
                right,
                size,
            } => self.float_binary(*dst, *op, *left, *right, *size),
            Op::FloatCompare {
                dst,
                op,
                left,
                right,
                size,
            } => self.float_compare(*dst, *op, *left, *right, *size),
            Op::FloatConst { dst, bits, size } => self.float_const(*dst, *bits, *size),
            Op::FloatConvert {
                dst,
                src,
                from,
                to,
                from_size,
                to_size,
                signed,
            } => self.float_convert(*dst, *src, *from, *to, *from_size, *to_size, *signed),
            Op::LoadFloat {
                dst,
                base,
                offset,
                size,
            } => {
                let address = self.read(*base);
                let register = self.float_destination(*dst);
                self.float_move(register, address, *offset, *size, Move::Load);
                self.write_float(*dst, register);
                self.release();
            }
            Op::StoreFloat {
                base,
                offset,
                src,
                size,
            } => {
                let address = self.read(*base);
                let value = self.read_float(*src);
                self.float_move(value, address, *offset, *size, Move::Store);
                self.release();
            }
            Op::Canonical {
                dst,
                src,
                size,
                signed,
            } => self.canonical_op(*dst, *src, *size, *signed),
            Op::CallIndirect {
                dst,
                callee,
                args,
                size,
                signed,
                variadic,
            } => {
                self.place_arguments(args, *variadic);
                // The callee's register survives the placement: a function with any call allocates
                // only callee-saved registers, so it is never one of the argument registers the
                // placement writes. A spilled callee is loaded after, into a scratch.
                let target = self.read(*callee);
                if *variadic {
                    self.no_vector_registers_used();
                }
                self.call_through(target);
                self.finish_call(*dst, *size, *signed);
            }
            Op::Call {
                dst,
                name,
                args,
                size,
                signed,
                variadic,
            } => {
                // A variadic callee writes the four register arguments into the caller's home area,
                // and it finds that area at **its own `rsp`** less the return address - so it is at
                // the caller's live `rsp`, not at a fixed frame offset. With no frame pointer those
                // are the same byte and the frame's reservation is the home area. With one they are
                // not: this moves `rsp` down for the call so the area really is where the callee will
                // look, and puts it back afterwards. Without this, `printf` after an `alloca` wrote
                // its arguments into the allocation - measured, not feared.
                let adjust = if self.frame_pointer {
                    let bytes = self.outgoing_base + self.outgoing_bytes;
                    (bytes + 15) / 16 * 16
                } else {
                    0
                };
                if adjust != 0 {
                    self.sub_rsp(adjust);
                }
                self.place_arguments(args, *variadic);
                if *variadic {
                    self.no_vector_registers_used();
                }
                self.call(name);
                self.finish_call(*dst, *size, *signed);
                if adjust != 0 {
                    self.add_rsp(adjust);
                }
            }
        }
    }

    // ---------------------------------------------------------------- operations with a shape

    /// `dst = left OP right`, in the destination's own register where one of the operands is
    /// already there. This is where most of the code size is won: the naive form moves both operands
    /// into scratch registers and the result out again, three moves around one `add`.
    fn binary(&mut self, dst: VReg, op: BinOp, left: VReg, right: Operand, size: u8, signed: bool) {
        // **A multiply's constant is `imul $imm, src, dst`** - `69 /r id`, which is not the `81` group
        // the other operations use, so it is asked about separately. Before this, `x * 1664525` cost a
        // `mov` to materialise the constant and then `0F AF` against it: two instructions per multiply,
        // in the hot loop the benchmark is made of.
        if let Operand::Immediate(value) = right {
            if op == BinOp::Mul {
                if multiply_immediate_fits(value, size) {
                    let source = self.read(left);
                    let target = self.destination(dst);
                    self.prefix_for(size, target, source);
                    if i8::try_from(value as i32).is_ok() {
                        self.byte(0x6B); // imul r, r/m, imm8
                        self.modrm(3, target.0, source);
                        self.byte(value as u8);
                    } else {
                        self.byte(0x69); // imul r, r/m, imm32
                        self.modrm(3, target.0, source);
                        self.bytes(&(value as u32).to_le_bytes());
                    }
                    self.extend_after_write(target, size, signed);
                    self.write(dst, target);
                    self.release();
                    return;
                }
                // **A multiply whose constant does not fit takes the register form**, with the
                // constant materialised into the destination's own register first: `imul` is
                // commutative, so `dst = left * dst` is the answer, and no scratch is needed. This path
                // used to reach `binary_immediate`, which is the `81` group and says so with an
                // `expect` - so a constant shared between a multiply and an addition (the elision marks
                // a constant carryable if *any* of its uses can carry it) would have panicked.
                let target = self.destination(dst);
                self.mov_imm(target, value);
                let source = self.read(left);
                self.prefix_for(size, target, source);
                self.byte(0x0F);
                self.byte(0xAF); // imul r, r/m
                self.modrm(3, target.0, source);
                // A 32-bit write clears bits 32-63 by itself, which is the extension; only a
                // signed one needs the move, because its canonical form is sign-extended.
                self.extend_after_write(target, size, signed);
                self.write(dst, target);
                self.release();
                return;
            }
            return self.binary_immediate(dst, op, left, value, size, signed);
        }
        let Operand::Value(right) = right else {
            unreachable!("an immediate returned above")
        };
        let left = self.read(left);
        let right = self.read(right);
        let swaps = commutative(op);
        let target = self.destination(dst);
        let target = if self.is_in(dst, left) {
            left
        } else if swaps && self.is_in(dst, right) {
            right
        } else if target != left && target != right {
            self.mov_reg(target, left, CopyReason::Uncoalesced);
            target
        } else {
            // The destination's own register holds the other operand and this operation does not
            // commute, so the answer is computed elsewhere and moved back.
            let scratch = self.scratch();
            self.mov_reg(scratch, left, CopyReason::Uncoalesced);
            scratch
        };
        let (accumulator, operand) = if swaps && target == right {
            (right, left)
        } else {
            (target, right)
        };
        match op {
            BinOp::Mul => {
                // imul puts one operand in the register field: `imul accumulator, operand`.
                self.prefix_for(size, accumulator, operand);
                self.bytes(&[0x0F, 0xAF]);
                self.modrm(3, accumulator.0, operand);
            }
            other => {
                let opcode = match other {
                    BinOp::Add => 0x01,
                    BinOp::Sub => 0x29,
                    BinOp::And => 0x21,
                    BinOp::Or => 0x09,
                    BinOp::Xor => 0x31,
                    unreachable => unreachable!("{unreachable:?} is not a binary operation"),
                };
                // `op accumulator, operand`: the accumulator is the r/m side.
                self.prefix_for(size, operand, accumulator);
                self.byte(opcode);
                self.modrm(3, operand.0, accumulator);
            }
        }
        // A 32-bit write clears bits 32-63 by itself, which is the extension; only a
        // signed one needs the move, because its canonical form is sign-extended.
        self.extend_after_write(target, size, signed);
        self.write(dst, target);
        self.release();
    }

    /// `dst = left << right`, or a right shift whose kind the operand's type decides. The count is
    /// only expressible in `cl`, which is not allocated, so one move is unavoidable.
    #[allow(clippy::too_many_arguments)] // the operation's shape *is* this long
    fn shift(
        &mut self,
        dst: VReg,
        left: VReg,
        right: Operand,
        left_shift: bool,
        arithmetic: bool,
        size: u8,
        signed: bool,
    ) {
        // **A constant count is an immediate**: `C1 /digit ib`, one instruction where the register
        // form needs the count in `%cl` (a `mov`) and the instruction itself. `D1 /digit` is the same
        // operation with the count implied to be 1, which is one byte fewer.
        if let Operand::Immediate(count) = right {
            let digit = match (left_shift, arithmetic) {
                (true, _) => 4,      // shl
                (false, true) => 7,  // sar
                (false, false) => 5, // shr
            };
            // **Three cases collapse into one, exactly as in `binary_immediate`**: compute in the
            // destination's register, move the operand in, or move in to `rax` for a spilled
            // destination. No scratch is asked for, because a shift's allocator contract reserves none
            // for a constant count - asking for one here panicked with "an operation is holding both
            // scratch registers already" the first time this ran on real C.
            let source = self.read(left);
            let target = self.destination(dst);
            if target != source {
                self.mov_reg(target, source, CopyReason::Uncoalesced);
            }
            self.prefix_for(size, Reg(0), target);
            if count == 1 {
                self.byte(0xD1);
                self.modrm(3, digit, target);
            } else {
                self.byte(0xC1);
                self.modrm(3, digit, target);
                self.byte(count as u8);
            }
            // A 32-bit write clears bits 32-63 by itself, which is the extension; only a
            // signed one needs the move, because its canonical form is sign-extended.
            self.extend_after_write(target, size, signed);
            self.write(dst, target);
            self.release();
            return;
        }
        let Operand::Value(right) = right else {
            unreachable!("an immediate returned above")
        };
        // The count goes to `rcx` because the instruction reads it there, so it is read *into* that
        // register rather than into a scratch and moved: a function with parameters and a shift has
        // no allocatable register left at all, so every operand is spilled - and reading the count
        // into a scratch as well made this operation want a third one, which was `unreachable!` and
        // became a panic the first time real C asked for `(low >> n) | (high << (64 - n))`.
        self.read_into(right, Reg::RCX);
        let source = self.read(left);
        let target = if self.is_in(dst, source) {
            source
        } else {
            let scratch = self.scratch();
            self.mov_reg(scratch, source, CopyReason::Uncoalesced);
            scratch
        };
        self.prefix_for(size, Reg(0), target);
        self.byte(0xD3);
        let extension = match (left_shift, arithmetic) {
            (true, _) => 4,      // shl
            (false, true) => 7,  // sar
            (false, false) => 5, // shr
        };
        self.modrm(3, extension, target);
        // A 32-bit write clears bits 32-63 by itself, which is the extension; only a
        // signed one needs the move, because its canonical form is sign-extended.
        self.extend_after_write(target, size, signed);
        self.write(dst, target);
        self.release();
    }

    /// `/` or `%`: `rax` holds the dividend and `rdx` the extension, so the operands are moved into
    /// the registers x86 names rather than into ones this allocator chose.
    fn divide(
        &mut self,
        dst: VReg,
        left: VReg,
        right: VReg,
        remainder: bool,
        signed: bool,
        size: u8,
    ) {
        self.read_into(left, Reg::RAX);
        let divisor = self.read_into(right, self.scratch[0]);
        if signed {
            self.bytes(&[0x48, 0x99]); // cqo
        } else {
            self.bytes(&[0x31, 0xD2]); // xor edx, edx
        }
        self.prefix_w(Reg(0), divisor);
        self.byte(0xF7);
        self.modrm(3, if signed { 7 } else { 6 }, divisor);
        let result = if remainder { Reg::RDX } else { Reg::RAX };
        self.canonicalise(result, size, signed);
        self.write(dst, result);
        self.release();
    }

    /// Unary `-` or `~`, in place when the value is already where the answer goes.
    fn unary(&mut self, dst: VReg, src: VReg, negate: bool, size: u8, signed: bool) {
        let source = self.read(src);
        let target = if self.scratches.contains(&source) || self.is_in(dst, source) {
            source
        } else {
            let target = self.destination(dst);
            self.mov_reg(target, source, CopyReason::Uncoalesced);
            target
        };
        self.prefix_for(size, Reg(0), target);
        self.byte(0xF7);
        self.modrm(3, if negate { 3 } else { 2 }, target);
        // A 32-bit write clears bits 32-63 by itself, which is the extension; only a
        // signed one needs the move, because its canonical form is sign-extended.
        self.extend_after_write(target, size, signed);
        self.write(dst, target);
        self.release();
    }

    /// A comparison into a 1 or 0: `cmp` the two registers the operands already live in, then `setcc`
    /// into the destination's own low byte and widen it there. The answer has no reason to pass
    /// through `rax`, and 317 of the corpus's copies were it doing so.
    /// `cmp left, right`, leaving the answer in the flags. The half a comparison has whether or not
    /// its answer becomes a value, so both shapes share it.
    /// Set the flags as `left OP right` would, **at the operands' own width**.
    ///
    /// The width is the whole point: a 32-bit `cmp` compares bits 0-31 and ignores the rest, which is what
    /// comparing two `int`s means - and it does not require the operands to have been widened first. This
    /// was 64-bit unconditionally, so every 32-bit comparison was fed by a `movslq` (`M212`).
    fn compare_flags(&mut self, left: VReg, right: Operand, size: u8) {
        // **At least 32 bits, and never wider than the value.** A narrower comparison can use the 32-bit
        // form because values are canonical: a `char` in a register has bits 8-31 repeating its sign or
        // zero, so the low 32 bits compare the same way the low 8 would - and the 32-bit form is a byte
        // shorter and, more to the point, does not require its operands to have been widened first.
        // `prefix_for` treats only four bytes specially, so the width has to be raised here (`M213`).
        let width = size.clamp(4, 8);
        let left = self.read(left);
        match right {
            Operand::Value(right) => {
                let right = self.read(right);
                self.prefix_for(width, right, left);
                self.byte(0x39); // cmp left, right
                self.modrm(3, right.0, left);
            }
            // Comparing with zero does not need a `cmp`: `test x, x` sets the same flags for every
            // condition this back end emits, in fewer bytes, and costs no immediate at all.
            Operand::Immediate(0) => {
                self.prefix_for(width, left, left);
                self.byte(0x85); // test left, left
                self.modrm(3, left.0, left);
            }
            Operand::Immediate(value) => {
                // **`x < constant` is the most common comparison in C** - every loop bound is one - and
                // this arm was the reason the width change looked inert: two of the three arms had been
                // given the width and this one still widened to 64 every time (`M213`).
                self.prefix_for(width, Reg(0), left);
                if let Ok(small) = i8::try_from(value as i64) {
                    self.byte(0x83);
                    self.modrm(3, 7, left);
                    self.byte(small as u8);
                } else {
                    self.byte(0x81);
                    self.modrm(3, 7, left);
                    self.bytes(&(value as i32).to_le_bytes());
                }
            }
        }
    }

    fn compare(
        &mut self,
        dst: VReg,
        op: crate::cir::CmpOp,
        left: VReg,
        right: Operand,
        size: u8,
        signed: bool,
    ) {
        self.compare_flags(left, right, size);
        let target = self.destination(dst);
        // `setcc` has no 64-bit form, and its operand is the r/m byte: a REX prefix is needed to
        // name `spl`, `bpl`, `sil` and `dil`, and for an extended register's high bit.
        if target.0 >= 4 {
            self.rex_byte(Reg(0), target);
        }
        self.bytes(&[0x0F, 0x90 | condition_code(op, signed)]);
        self.modrm(3, 0, target);
        self.canonicalise(target, 1, false);
        self.write(dst, target);
        self.release();
    }

    /// `dst = left OP constant`, with the constant in the instruction. Only the operations whose
    /// encoding has that field: `mul` takes three operands and a register, and a shift's count is a
    /// register, so neither comes here.
    fn binary_immediate(
        &mut self,
        dst: VReg,
        op: BinOp,
        left: VReg,
        value: u64,
        size: u8,
        signed: bool,
    ) {
        let extension =
            immediate_extension(op).expect("only an operation with an immediate field gets here");
        // Three cases collapse into one: the destination's register is the left operand's (compute
        // there), or it is another register (move the operand in), or it is a spilled destination
        // whose spare is `rax` (move in as well). A constant has no other operand to collide with, so
        // unlike `binary` there is no scratch case.
        let left = self.read(left);
        let target = self.destination(dst);
        // **Adding, subtracting, or-ing or x-oring zero is a copy, and the copy is already made.**
        // 136 bytes over 155 corpus programs, every one of them `mov %r8,%r9; add $0x0,%r9`. It is
        // safe to leave the flags alone because nothing here reads them across an operation: a
        // comparison computes its answer inside its own encoding, and a branch compares and jumps in
        // one op. That was true before this change - the instructions were simply pointless.
        //
        // **`and` and the shifts are deliberately absent.** `x & 0` is 0 and not `x`, so dropping it
        // would be a wrong answer; `shl`/`shr`/`sar` by zero *are* copies, and they do not occur in
        // the corpus (measured: not one in 155 programs), so `shift` has no such case to skip. A
        // reader who sees an "incomplete" list should find this paragraph before completing it.
        if value == 0 && matches!(op, BinOp::Add | BinOp::Sub | BinOp::Or | BinOp::Xor) {
            if target != left {
                self.mov_reg(target, left, CopyReason::Uncoalesced);
            }
            // A 32-bit write clears bits 32-63 by itself, which is the extension; only a
            // signed one needs the move, because its canonical form is sign-extended.
            self.extend_after_write(target, size, signed);
            self.write(dst, target);
            self.release();
            return;
        }
        if target != left {
            self.mov_reg(target, left, CopyReason::Uncoalesced);
        }
        self.prefix_for(size, Reg(0), target);
        if let Ok(small) = i8::try_from(value as i64) {
            self.byte(0x83);
            self.modrm(3, extension, target);
            self.byte(small as u8);
        } else {
            self.byte(0x81);
            self.modrm(3, extension, target);
            self.bytes(&(value as i32).to_le_bytes());
        }
        // A 32-bit write clears bits 32-63 by itself, which is the extension; only a
        // signed one needs the move, because its canonical form is sign-extended.
        self.extend_after_write(target, size, signed);
        self.write(dst, target);
        self.release();
    }

    // ---------------------------------------------------------------- floating point

    /// Move a floating-point value: a register copy, a load, or a store, in the type's width.
    ///
    /// The REX byte comes after the mandatory prefix and is not optional: an XMM register above
    /// `xmm7` and an address base above `r7` are only nameable through it, and without it the
    /// instruction silently addresses `rax` instead of `r8`.
    fn float_move(&mut self, to: Reg, base: Reg, offset: i32, size: u8, what: Move) {
        match what {
            Move::Register => {
                self.prefix(to, base);
                self.bytes(&[0x0F, 0x28]); // movaps: every bit, whatever the type
                self.modrm(3, to.0, base);
            }
            Move::Load => {
                self.float_prefix(size);
                self.prefix(to, base);
                self.bytes(&[0x0F, 0x10]);
                self.memory_operand(to.0, base, offset);
            }
            Move::Store => {
                self.float_prefix(size);
                self.prefix(to, base);
                self.bytes(&[0x0F, 0x11]);
                self.memory_operand(to.0, base, offset);
            }
            Move::LoadUnaligned => {
                self.prefix(to, base);
                self.bytes(&[0x0F, 0x10]); // movups
                self.memory_operand(to.0, base, offset);
            }
            Move::StoreUnaligned => {
                self.prefix(to, base);
                self.bytes(&[0x0F, 0x11]); // movups
                self.memory_operand(to.0, base, offset);
            }
        }
    }

    /// The mandatory prefix a floating-point instruction carries: `F2` for `double`, `F3` for
    /// `float`.
    fn float_prefix(&mut self, size: u8) {
        self.byte(if size == 8 { 0xF2 } else { 0xF3 });
    }

    /// `dst = left OP right` on XMM registers, in the type's width.
    fn float_binary(&mut self, dst: VReg, op: BinOp, left: VReg, right: VReg, size: u8) {
        let left_register = self.read_float(left);
        let right_register = self.read_float(right);
        // SSE's two-operand form is `op xmm1, xmm2/m`: the *register* field is the destination and
        // the r/m field the source, which is the opposite way round from the integer operations.
        let destination = self.float_destination(dst);
        // When the destination is memory its spare is `xmm0`, and `left` may already be in it: then
        // it *is* the accumulator, and asking for a third scratch register - which does not exist -
        // would be the alternative.
        let spare_holds_left =
            self.scratches.contains(&destination) && destination == left_register;
        let (target, source) = if self.is_in_float(dst, left_register) || spare_holds_left {
            (left_register, right_register)
        } else if matches!(op, BinOp::Add | BinOp::Mul) && self.is_in_float(dst, right_register) {
            // Adding and multiplying commute, so the destination's register can hold either operand.
            (right_register, left_register)
        } else if destination != left_register && destination != right_register {
            self.float_move(destination, left_register, 0, size, Move::Register);
            (destination, right_register)
        } else {
            // The destination's register holds an operand that is still live - the register was
            // freed by *another* interval ending here - so copying into it would destroy that
            // operand before the operation reads it.
            let scratch = self.float_scratch();
            self.float_move(scratch, left_register, 0, size, Move::Register);
            (scratch, right_register)
        };
        self.float_prefix(size);
        self.prefix(target, source);
        self.bytes(&[0x0F, float_opcode(op)]);
        self.modrm(3, target.0, source);
        self.write_float(dst, target);
        self.release();
    }

    /// A floating-point comparison, answering 1 or 0 in a general register.
    ///
    /// `ucomisd` sets the flags as an unsigned comparison does, and a NaN sets carry and parity
    /// together. C says a comparison involving a NaN is false except `!=`, so the two orders a NaN
    /// would otherwise pass - `setb` and `setbe` - are avoided by asking whether the *second* operand
    /// is the greater one; `==` and `!=` are asked directly and corrected with the parity flag.
    fn float_compare(
        &mut self,
        dst: VReg,
        op: crate::cir::CmpOp,
        left: VReg,
        right: VReg,
        size: u8,
    ) {
        let left = self.read_float(left);
        let right = self.read_float(right);
        use crate::cir::CmpOp;
        let (first, second, condition) = match op {
            CmpOp::Less => (right, left, 7),         // seta
            CmpOp::LessEqual => (right, left, 3),    // setae
            CmpOp::Greater => (left, right, 7),      // seta
            CmpOp::GreaterEqual => (left, right, 3), // setae
            CmpOp::Eq => (left, right, 4),           // sete, with parity
            CmpOp::Ne => (left, right, 5),           // setne, with parity
        };
        // `ucomisd` carries `66` and `ucomiss` carries nothing: this is the one floating-point
        // instruction whose prefix is not the arithmetic one, and `F2 0F 2E` is not an instruction
        // at all - which the processor says by refusing to run it.
        if size == 8 {
            self.byte(0x66);
        }
        // The REX byte names a register above `xmm7`, and without it the operand is read as
        // `xmm0`-`xmm7`: a silent wrong answer rather than a fault, because both are valid.
        self.prefix(first, second);
        self.bytes(&[0x0F, 0x2E]); // ucomisd / ucomiss
        self.modrm(3, first.0, second);
        self.byte(0x40);
        self.bytes(&[0x0F, 0x90 | condition]);
        self.modrm(3, 0, Reg::RAX);
        if matches!(op, CmpOp::Eq | CmpOp::Ne) {
            // Equality is "equal *and* not unordered", so it asks for `setnp`; inequality is
            // "unequal *or* unordered", so it asks for `setp`. Using `setp` for both would make every
            // equal comparison false, which is a quiet way to lose an `if`.
            let parity = if op == CmpOp::Eq { 0x9B } else { 0x9A }; // setnp / setp
            self.bytes(&[0x0F, parity]);
            self.modrm(3, 1, Reg::RCX);
            let opcode = if op == CmpOp::Eq { 0x20 } else { 0x08 }; // and al, cl / or al, cl
            self.bytes(&[opcode, 0xC8]);
        }
        self.bytes(&[0x48, 0x0F, 0xB6, 0xC0]); // movzx rax, al
        self.write(dst, Reg::RAX);
        self.release();
    }

    /// A floating-point constant, whose bits travel through a general register.
    fn float_const(&mut self, dst: VReg, bits: u64, size: u8) {
        let target = self.float_destination(dst);
        // `self.scratch()`, not `rax`: the bits travel through a general register, and a
        // register the allocator does not know about is one it may be holding a live value in.
        // It held the return buffer of a function returning a struct, which the constant then
        // overwrote - the caller's copy was written through a *double*'s bits.
        let staging = self.scratch();
        self.mov_imm(staging, bits);
        self.byte(0x66); // the mandatory prefix, before the REX byte
        if size == 8 {
            self.prefix_w(target, staging);
            self.bytes(&[0x0F, 0x6E]); // movq xmm, r64
        } else {
            self.prefix(target, staging);
            self.bytes(&[0x0F, 0x6E]); // movd xmm, r32
        }
        self.modrm(3, target.0, staging);
        self.write_float(dst, target);
        self.release();
    }

    /// A conversion involving a floating-point type: between widths, from an integer, or to one.
    #[allow(clippy::too_many_arguments)] // the shape of a conversion is this long
    fn float_convert(
        &mut self,
        dst: VReg,
        src: VReg,
        from: super::Class,
        to: super::Class,
        from_size: u8,
        to_size: u8,
        signed: bool,
    ) {
        match (from, to) {
            (super::Class::Float, super::Class::Float) => {
                let target = self.float_destination(dst);
                let source = self.read_float(src);
                if target != source {
                    self.float_move(target, source, 0, 8, Move::Register);
                }
                if from_size == 4 && to_size == 8 {
                    self.byte(0xF3);
                    self.prefix(target, target);
                    self.bytes(&[0x0F, 0x5A]); // cvtss2sd
                    self.modrm(3, target.0, target);
                } else if from_size == 8 && to_size == 4 {
                    self.byte(0xF2);
                    self.prefix(target, target);
                    self.bytes(&[0x0F, 0x5A]); // cvtsd2ss
                    self.modrm(3, target.0, target);
                }
                // The source and destination are the same register here, and a register above
                // `xmm7` is only nameable through a REX byte.
                self.write_float(dst, target);
            }
            (super::Class::Integer, super::Class::Float) => {
                let target = self.float_destination(dst);
                // A 32-bit integer is extended to 64 first, so one conversion serves both widths,
                // and an unsigned 32-bit one is already a positive 64-bit value.
                let source = self.read(src);
                self.extend_to_whole(source, from_size, signed);
                self.float_prefix(to_size);
                // The REX byte carries the 64-bit operand size, without which the instruction would
                // read the 32-bit half of a register, and the high bits of both registers.
                self.prefix_w(target, source);
                self.bytes(&[0x0F, 0x2A]); // cvtsi2sd / cvtsi2ss
                self.modrm(3, target.0, source);
                self.write_float(dst, target);
            }
            (super::Class::Integer, super::Class::Integer) => {
                unreachable!("an integer conversion is not a floating-point one")
            }
            (super::Class::Float, super::Class::Integer) => {
                let target = self.destination(dst);
                let source = self.read_float(src);
                self.float_prefix(from_size);
                // A 64-bit destination, for the same reason as the conversion the other way.
                self.prefix_w(target, source);
                self.bytes(&[0x0F, 0x2C]); // cvttsd2si / cvttss2si
                self.modrm(3, target.0, source);
                // The conversion fills a whole 64-bit register; a narrower C type keeps its low
                // bytes, which is what the canonical form does next.
                self.canonicalise(target, to_size, signed);
                self.write(dst, target);
            }
        }
        self.release();
    }

    /// Whether a value lives in this XMM register.
    fn is_in_float(&self, value: VReg, register: Reg) -> bool {
        matches!(self.allocation.location(value), Location::Float(other) if other == register)
    }

    /// Extend a value of `width` bytes to the whole register, with the type's sign; nothing at all
    /// when it is already whole.
    fn extend_to_whole(&mut self, register: Reg, width: u8, signed: bool) {
        match (width, signed) {
            (8, _) => {}
            (4, true) => self.widen_reg(register, &[0x63]),
            (4, false) => {
                self.prefix(register, register);
                self.byte(0x89);
                self.modrm(3, register.0, register);
            }
            (2, true) => self.widen_reg(register, &[0x0F, 0xBF]),
            (2, false) => self.widen_reg(register, &[0x0F, 0xB7]),
            (1, true) => self.widen_reg(register, &[0x0F, 0xBE]),
            (1, false) => self.widen_reg(register, &[0x0F, 0xB6]),
            (other, _) => unreachable!("extending a {other}-byte value"),
        }
    }

    /// Truncate to the type's width and extend back: in place when the value is where it is going.
    fn canonical_op(&mut self, dst: VReg, src: VReg, size: u8, signed: bool) {
        let source = self.read(src);
        let target = if self.scratches.contains(&source) || self.is_in(dst, source) {
            source
        } else {
            let target = self.destination(dst);
            self.mov_reg(target, source, CopyReason::Lowering);
            target
        };
        self.canonicalise(target, size, signed);
        self.write(dst, target);
        self.release();
    }

    /// Whether a value lives in this register.
    fn is_in(&self, value: VReg, register: Reg) -> bool {
        matches!(self.allocation.location(value), Location::Register(other) if other == register)
    }

    /// The register an operation computes its result in when the destination is memory: `rax` is
    /// never allocated, so it is always free.
    fn destination(&self, dst: VReg) -> Reg {
        match self.allocation.location(dst) {
            Location::Register(register) => register,
            Location::Spill(_) => Reg::RAX,
            Location::Float(_) => unreachable!("an integer result in an XMM register"),
        }
    }

    /// The same for a floating-point result, whose spare is `xmm0`.
    ///
    /// A value in a *general* register here is a mistake in the lowering's classes, and using that
    /// register's number as an XMM number would address a different register quietly - which is how
    /// a float load read the wrong one once already.
    fn float_destination(&mut self, dst: VReg) -> Reg {
        match self.allocation.location(dst) {
            Location::Float(register) => register,
            Location::Spill(_) => {
                // Claimed like any other register the operation is holding: no operand read for the
                // same operation may be handed the register the answer is computed in.
                if !self.scratches.contains(&FLOAT_RESULT) {
                    self.scratches.push(FLOAT_RESULT);
                }
                FLOAT_RESULT
            }
            Location::Register(_) => unreachable!("a floating-point result in a general register"),
        }
    }

    /// Where a floating-point value lives, in an XMM register: a spilled one is loaded for this use.
    fn read_float(&mut self, value: VReg) -> Reg {
        match self.allocation.location(value) {
            Location::Float(register) => register,
            Location::Register(_) => unreachable!("an integer value read as floating point"),
            Location::Spill(offset) => {
                let scratch = self.float_scratch();
                self.float_move(
                    scratch,
                    self.base(),
                    self.spill_base + offset,
                    8,
                    Move::Load,
                );
                scratch
            }
        }
    }

    /// Write a floating-point result back to where it lives.
    fn write_float(&mut self, dst: VReg, register: Reg) {
        match self.allocation.location(dst) {
            Location::Float(target) => {
                if target != register {
                    self.float_move(target, register, 0, 8, Move::Register);
                }
            }
            Location::Register(_) => {
                unreachable!("a floating-point value written to a general one")
            }
            Location::Spill(offset) => {
                self.float_move(
                    register,
                    self.base(),
                    self.spill_base + offset,
                    8,
                    Move::Store,
                );
            }
        }
    }

    /// The spare XMM register an operation uses for a spilled operand: `xmm0` first, then `xmm1`.
    fn float_scratch(&mut self) -> Reg {
        let register = if !self.scratches.contains(&FLOAT_SCRATCH) {
            FLOAT_SCRATCH
        } else if !self.scratches.contains(&FLOAT_SECOND) {
            FLOAT_SECOND
        } else {
            unreachable!("an operation is holding both floating-point scratch registers")
        };
        self.scratches.push(register);
        register
    }

    /// Where a value lives, in a register: a spilled one is loaded into a scratch for this use.
    fn read(&mut self, value: VReg) -> Reg {
        // Every register this operation reads must be one it *declared*: an operand left out of
        // `Op::operands` ends its live range here, the allocator is free to hand its register to the
        // destination, and the instruction reads from wherever the destination landed. Five times in
        // this back end, every time found by reading code - this makes it a test's job instead.
        // **In a `cfg` block, not only in `debug_assert!`**: the macro type-checks its arguments even
        // when it compiles to nothing, so a field that exists only in debug builds needs the whole
        // assertion to exist only in debug builds (`M184`'s E0425, learned again).
        #[cfg(debug_assertions)]
        debug_assert!(
            self.operands.contains(&value),
            "an operation reads v{} and did not declare it in `each_operand`: {}",
            value.0,
            self.encoded
        );
        match self.allocation.location(value) {
            Location::Register(register) => register,
            Location::Float(_) => unreachable!("a floating-point value read as an integer"),
            Location::Spill(offset) => {
                let scratch = self.scratch();
                self.mov_reg_from_memory(scratch, self.spill_base + offset);
                scratch
            }
        }
    }

    /// Read a value into a specific register, which division and comparison need: `rax` holds the
    /// dividend, and `r10`/`r11` are the operands' homes.
    fn read_into(&mut self, value: VReg, wanted: Reg) -> Reg {
        match self.allocation.location(value) {
            // A general-register path never receives a floating-point value; the float paths read
            // their own operands. Reaching here with one is a bug in the lowering's classes.
            Location::Float(_) => {
                unreachable!("an integer operation reads a floating-point value")
            }
            Location::Register(register) => {
                if register != wanted {
                    self.mov_reg(wanted, register, CopyReason::Fixed);
                }
            }
            Location::Spill(offset) => self.mov_reg_from_memory(wanted, self.spill_base + offset),
        }
        if wanted.0 >= 10 && !self.scratches.contains(&wanted) {
            self.scratches.push(wanted);
        }
        wanted
    }

    /// Put the arguments where the call will find them: the first four in `rcx`, `rdx`, `r8` and
    /// `r9`, the rest in the outgoing slots. One place, because a direct call and a call through a
    /// pointer pass their arguments the same way, and two copies of this would drift.
    ///
    /// A *variadic* call also copies each floating-point argument into the general register of its
    /// own position: Win64 requires it, and it is what makes one eight-byte-per-argument walk read a
    /// list that mixes the two classes (ADR-006). The copy is `movq`, straight out of the XMM register
    /// the value is going to.
    fn place_arguments(&mut self, args: &[VReg], variadic: bool) {
        // Where each argument goes: **the position picks the register**, and the argument's class
        // picks which file it is in. `f(int a, double b, double c)` has `b` in `xmm1` and `c` in
        // `xmm2`, not `xmm0` and `xmm1` - which is what clang's own output says, and what a per-class
        // counter gets wrong while every test that compiles both sides itself still passes.
        let mut plan = Vec::with_capacity(args.len());
        for (position, argument) in args.iter().enumerate() {
            let class = self.class_of(*argument);
            let target = if position < super::ARGUMENT_REGISTERS.len() {
                match class {
                    super::Class::Integer => Target::Integer(super::ARGUMENT_REGISTERS[position]),
                    super::Class::Float => Target::Float(super::FLOAT_ARGUMENTS[position]),
                }
            } else {
                let slot = position - super::ARGUMENT_REGISTERS.len();
                // The shadow space is the first thirty-two bytes of the area either way; only the
                // register the area is measured from changes.
                Target::Stack(32 + 8 * slot as i32)
            };
            plan.push((*argument, class, target));
        }
        // The stack arguments go first: a store cannot disturb a register, while a register move
        // could disturb a value that has not been stored yet.
        for (argument, class, target) in &plan {
            let Target::Stack(offset) = target else {
                continue;
            };
            match class {
                super::Class::Integer => {
                    let register = self.read(*argument);
                    self.mov_memory_from_reg_to(self.argument_register(), *offset, register);
                }
                super::Class::Float => {
                    let register = self.read_float(*argument);
                    self.float_move(register, self.argument_register(), *offset, 8, Move::Store);
                }
            }
            self.release();
        }
        // Nothing collides, and it cannot: a function that makes a call allocates only callee-saved
        // registers - `Registers` gives the caller-saved ones to functions that call nothing - so no
        // argument's value is ever in one of the registers the arguments have to go to. The staging
        // area this used to need, and the second pass that filled it, are gone.
        //
        // The check is a `debug_assert` because there is nothing to do about the answer: the fallback
        // it used to select no longer exists. A release build therefore trusts the invariant above,
        // which is where it belongs - written down, and asserted wherever the tests run.
        debug_assert!(
            !self.arguments_collide(&plan),
            "an argument's value is in another argument's register: the staging area is needed again"
        );
        for (position, (argument, class, target)) in plan.iter().enumerate() {
            match (class, target) {
                (super::Class::Integer, Target::Integer(register)) => {
                    self.read_into(*argument, *register);
                }
                (super::Class::Float, Target::Float(register)) => {
                    let source = self.read_float(*argument);
                    if source != *register {
                        self.float_move(*register, source, 0, 8, Move::Register);
                    }
                    if variadic {
                        // The same sixty-four bits, into the general register of the same position:
                        // Win64's duplicate, which is what lets a callee read the list one eight-byte
                        // slot at a time (ADR-006).
                        self.integer_from_float(super::ARGUMENT_REGISTERS[position], source);
                    }
                }
                // A stack argument is already where it belongs.
                (_, Target::Stack(_)) => {}
                (class, target) => unreachable!("a {class:?} argument at {target:?}"),
            }
            self.release();
        }
    }

    /// What a call leaves behind: its result in `rax`, with the upper bits of a narrow one
    /// unspecified, so they are canonicalised rather than trusted. A floating-point result comes back
    /// in `xmm0`, which is the ABI round this back end has not finished.
    fn finish_call(&mut self, dst: Option<VReg>, size: u8, signed: bool) {
        let Some(dst) = dst else { return };
        if self.class_of(dst) == super::Class::Float {
            let register = self.float_destination(dst);
            self.float_move(register, super::FLOAT_ARGUMENTS[0], 0, size, Move::Register);
            self.write_float(dst, register);
        } else {
            self.canonicalise(Reg::RAX, size, signed);
            self.write(dst, Reg::RAX);
        }
    }

    /// `call r/m64`: the same call as a direct one, with the target in a register. `/2` is the
    /// indirect form, and the register is the r/m field.
    fn call_through(&mut self, target: Reg) {
        self.prefix(Reg(0), target);
        self.byte(0xFF);
        self.modrm(3, 2, target);
    }

    /// Which register file a value belongs to, from the function's table.
    fn class_of(&self, value: VReg) -> super::Class {
        self.classes
            .get(value.0 as usize)
            .copied()
            .unwrap_or(super::Class::Integer)
    }

    /// Whether moving the arguments into their registers, in order, can destroy one that has not
    /// been read yet: an argument whose register is a *later* argument's register.
    /// Whether putting the arguments in their registers would destroy one another: an argument whose
    /// value already sits in the register that *another* position needs is the case, and the answer
    /// decides the answer to "can the moves be independent".
    ///
    /// Each file is checked against its own, because they are disjoint - an integer in `rdx` is not
    /// disturbed by a `double` going to `xmm1` - and the corpus has no call in which either file
    /// collides, so the moves are independent and nothing is staged. A spilled argument is read straight
    /// from its slot into the register that needs it, so it is never in the way.
    fn arguments_collide(&self, plan: &[(VReg, super::Class, Target)]) -> bool {
        plan.iter()
            .enumerate()
            .any(|(position, (argument, class, target))| {
                let held = match self.allocation.location(*argument) {
                    Location::Register(register) => register,
                    Location::Float(register) => register,
                    Location::Spill(_) => return false,
                };
                let file: &[Reg] = match (class, target) {
                    (super::Class::Integer, Target::Integer(_)) => &super::ARGUMENT_REGISTERS,
                    (super::Class::Float, Target::Float(_)) => &super::FLOAT_ARGUMENTS,
                    // A stack argument is written before any register is touched, so it is read only.
                    _ => return false,
                };
                file.iter()
                    .position(|register| *register == held)
                    .is_some_and(|other| other != position)
            })
    }

    /// `movq r64, xmm`: the value's sixty-four bits, into a general register. Used for the variadic
    /// duplicate, where the same `double` has to reach a callee that reads the general file.
    fn integer_from_float(&mut self, to: Reg, from: Reg) {
        self.byte(0x66);
        // The prefix takes the same two registers `modrm` does, in the same order: `0F 7E` names the
        // XMM register in the *reg* field and the general one in the *r/m* field, so `R` belongs to
        // `from` and `B` to `to`. Swapping them emits `movq %xmm15, %rax` where `movq %xmm7, %r8` was
        // asked for - an instruction that names two registers the operation never mentioned, and
        // assembles happily. The prefix and `modrm` have to be told the same thing in the same order;
        // every one of the encoding faults this file has had is that sentence.
        self.prefix_w(from, to);
        self.bytes(&[0x0F, 0x7E]);
        self.modrm(3, from.0, to);
    }

    /// A register for a spilled operand: the function's two scratch registers, and no third. An
    /// operation holds at most two, and asking for a third means it would clobber one it is still
    /// using.
    fn scratch(&mut self) -> Reg {
        let [first, second] = self.scratch;
        let register = if !self.scratches.contains(&first) {
            first
        } else if !self.scratches.contains(&second) {
            second
        } else {
            unreachable!("an operation is holding both scratch registers already")
        };
        self.scratches.push(register);
        register
    }

    fn release(&mut self) {
        self.scratches.clear();
    }

    /// Write a computed value back to where the destination lives.
    fn write(&mut self, dst: VReg, register: Reg) {
        match self.allocation.location(dst) {
            Location::Register(target) => {
                if target != register {
                    self.mov_reg(target, register, CopyReason::Home);
                }
            }
            Location::Float(_) => unreachable!("a floating-point value written by an integer op"),
            Location::Spill(offset) => self.mov_memory_from_reg(self.spill_base + offset, register),
        }
    }

    // ---------------------------------------------------------------- encoding

    fn byte(&mut self, byte: u8) {
        self.code.push(byte);
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.code.extend_from_slice(bytes);
    }

    fn label(&mut self, index: usize) {
        if self.labels.len() <= index {
            self.labels.resize(index + 1, None);
        }
        self.labels[index] = Some(self.code.len());
    }

    fn jump(&mut self, target: usize) {
        self.byte(0xE9);
        self.fixup(target);
    }

    /// One of two blocks, whichever falls through. The common shape is one side falling through, and
    /// testing for that side first keeps an extra jump out of the instruction stream.
    fn branch_either(
        &mut self,
        taken: u8,
        not_taken: u8,
        then: usize,
        otherwise: usize,
        index: usize,
    ) {
        if otherwise == index + 1 {
            self.branch(then, taken);
        } else if then == index + 1 {
            self.branch(otherwise, not_taken);
        } else {
            self.branch(then, taken);
            self.jump(otherwise);
        }
    }

    fn branch(&mut self, target: usize, condition: u8) {
        self.bytes(&[0x0F, 0x80 | condition]);
        self.fixup(target);
    }

    fn fixup(&mut self, label: usize) {
        self.fixups.push(Fixup {
            at: self.code.len(),
            label,
        });
        self.bytes(&[0, 0, 0, 0]);
    }

    /// The address of a thread-local object, which is a *call*: the runtime owns the block and
    /// only it knows where this thread's copy of the object begins.
    ///
    /// `__xcc_tls(offset, total, template)` returns `block + offset`, allocating the block on this
    /// thread's first use and copying `total` bytes of `template` into it. The offset
    /// and the block's size are the linker's to decide - it is the one that lays the block out - so
    /// they reach the call through words in `.data` that the linker fills, which is why this reads
    /// two of them rather than taking immediates.
    ///
    /// Win64 argument order: `rcx`, `rdx`, `r8`, `r9`. Five instructions and three relocations, and
    /// a program that touches a `_Thread_local` object in a loop pays them every time: the fast
    /// route is the PE TLS directory, which the loader fills and which this linker does not write
    /// yet (PLAN.md says so where the choice is made).
    fn thread_address(&mut self, dst: VReg, symbol: &str) {
        // rcx = this object's offset in the block
        self.mov_reg_from_memory_with_relocation(Reg::RCX, format!("__xcc_tls_offset_{symbol}"));
        // rdx = the block's size, which is how much the runtime copies when a thread first asks
        self.mov_reg_from_memory_with_relocation(Reg::RDX, "__xcc_tls_total".to_owned());
        // r8 = the template: every object's initial bytes, laid out the way the block is
        self.prefix_w(Reg::R8, Reg(0));
        self.byte(0x8D);
        self.byte((((Reg::R8).0 & 7) << 3) | 0b101);
        self.relocations.push(Relocation {
            offset: self.code.len() as u32,
            symbol: "__xcc_tls_template".to_owned(),
            kind: RelocKind::Rel32,
        });
        self.bytes(&[0, 0, 0, 0]);
        self.call("__xcc_tls");
        // The call returns `block + offset` in `rax` already; the value goes where it lives.
        self.write(dst, Reg::RAX);
        self.release();
    }

    /// `lock cmpxchg [pointer], desired`, with `expected` in `rax` - which is where the instruction
    /// demands the comparand, and which nothing is allocated to, so no live value is disturbed. The
    /// value read comes back in `rax`.
    ///
    /// The `lock` prefix is not decoration: without it the operation is a read, a comparison and a
    /// write that two threads can interleave, which is the one thing this exists to prevent.
    /// `mov rax, gs:[offset]`: a segment prefix, then an absolute displacement.
    ///
    /// `8B 04 25 <disp32>` is `mov eax, [disp32]` - `04` is the modrm for "register 0, a SIB byte
    /// follows" and `25` is the SIB for "no index, no base, an absolute address" - and a REX.W makes
    /// it 64 bits. The byte and word forms read with `movzx`, so the value arrives zero-extended and
    /// the lowering's `Canonical` puts the type's own sign on it, exactly as a narrow `cmpxchg`'s
    /// result gets it.
    /// `mov rax, gs:[base + offset]`, then `rax` wherever the value was wanted: the segment prefix
    /// applies to the address, not to the register, so the displacement form (`gs:[0x30]`) and the
    /// computed one (`gs:[rcx]`) are one encoding with different addressing modes.
    fn segment_read(&mut self, dst: VReg, segment: Segment, base: Reg, offset: i32, size: u8) {
        self.byte(match segment {
            Segment::Fs => 0x64,
            Segment::Gs => 0x65,
        });
        // `movzx rax, byte ptr [base]` for the two narrow widths - zero-extending is what an
        // unsigned read means - and `mov eax, [base]` for four, which zeroes the upper half by
        // itself. One opcode table, one prefix question: a 64-bit read says so in the REX byte, and
        // the others need REX only to name an extended base register.
        let opcode: &[u8] = match size {
            1 => &[0x0F, 0xB6],
            2 => &[0x0F, 0xB7],
            _ => &[0x8B],
        };
        if size == 8 {
            self.prefix_w(Reg(0), base);
        } else {
            self.prefix(Reg(0), base);
        }
        self.bytes(opcode);
        self.memory_operand(0, base, offset);
        if self.allocation.location(dst) != Location::Register(Reg::RAX) {
            self.write(dst, Reg::RAX);
        }
    }

    fn atomic_cas(
        &mut self,
        dst: VReg,
        pointer: &Operand,
        expected: &Operand,
        desired: &Operand,
        size: u8,
    ) {
        let address = self.scratch();
        if let Operand::Immediate(bits) = pointer {
            self.mov_imm(address, *bits);
        } else if let Operand::Value(value) = pointer {
            self.read_into(*value, address);
        }
        let value = self.scratch();
        if let Operand::Immediate(bits) = desired {
            self.mov_imm(value, *bits);
        } else if let Operand::Value(register) = desired {
            self.read_into(*register, value);
        }
        if let Operand::Immediate(bits) = expected {
            self.mov_imm(Reg::RAX, *bits);
        } else if let Operand::Value(register) = expected {
            self.read_into(*register, Reg::RAX);
        }
        // `lock cmpxchg [r/m], r`: 64 bits with a REX.W, 32 without, 16 with a `66` in front of the
        // lock, and 8 bits through the other opcode (`B0`). The accumulator is `rax`, `eax`, `ax` or
        // `al` by the same width, which is why one register serves all four.
        if size == 2 {
            self.byte(0x66);
        }
        self.byte(0xF0);
        match size {
            8 => self.prefix_w(value, address),
            1 => {
                // Always a REX byte, even for a register below eight: without one, `r4` to `r7` name
                // `ah`, `ch`, `dh` and `bh` - *different* registers - and `prefix`, which emits only
                // what is needed for an extended register, would name the wrong one. Today neither
                // operand can land there (the scratch pair is `r10`/`r11` or `rcx`/`rdx` and the
                // pool in that case starts at `r8`), and that is exactly the kind of invariant a
                // register-pool change breaks silently.
                self.rex_byte(value, address);
            }
            _ => self.prefix(value, address),
        }
        self.bytes(&[0x0F, if size == 1 { 0xB0 } else { 0xB1 }]);
        self.modrm(0, value.0, address);
        // The old value is in `rax`, which is where the result goes too.
        if self.allocation.location(dst) != Location::Register(Reg::RAX) {
            self.write(dst, Reg::RAX);
        }
        self.release();
    }

    /// `mov r64, [rip + disp32]`: a load from a named object, with the displacement a relocation.
    fn mov_reg_from_memory_with_relocation(&mut self, register: Reg, symbol: String) {
        self.prefix_w(register, Reg(0));
        self.byte(0x8B);
        self.byte(((register.0 & 7) << 3) | 0b101);
        self.relocations.push(Relocation {
            offset: self.code.len() as u32,
            symbol,
            kind: RelocKind::Rel32,
        });
        self.bytes(&[0, 0, 0, 0]);
    }

    fn call(&mut self, name: &str) {
        self.byte(0xE8);
        self.relocations.push(Relocation {
            offset: self.code.len() as u32,
            symbol: name.to_string(),
            kind: RelocKind::Rel32,
        });
        self.bytes(&[0, 0, 0, 0]);
    }

    /// Resolve every jump. A relative displacement is measured from the byte after it, which is
    /// what `rel32` means and the only place that fact appears.
    fn patch(&mut self) {
        for fixup in &self.fixups {
            let target = self.labels[fixup.label].unwrap_or(self.code.len());
            let displacement = target as i64 - (fixup.at as i64 + 4);
            self.code[fixup.at..fixup.at + 4].copy_from_slice(&(displacement as i32).to_le_bytes());
        }
    }

    fn modrm(&mut self, mode: u8, reg: u8, rm: Reg) {
        self.byte((mode << 6) | ((reg & 7) << 3) | (rm.0 & 7));
        // Only a memory operand needs a SIB byte: `mod = 3` names a register, and a register that
        // happens to be number four (`rsp`) has no addressing mode at all.
        if mode != 3 && rm.0 & 7 == 4 {
            // A base of `rsp` or `r12` needs a SIB byte to say "no index, base is rsp".
            self.byte(0x24);
        }
    }

    fn mov_reg(&mut self, to: Reg, from: Reg, reason: CopyReason) {
        if to == from {
            // **Counted only when it is emitted**, which is why the reason is a parameter rather
            // than a `count_copy` before the call: tagging the call counted the copies this
            // function elides, and the first run reported a *negative* untagged remainder (`M210`).
            return;
        }
        // **A debug build only**: the count is a diagnosis, and an atomic add per copy is not
        // something a release compile should pay for a number nobody asks for. `XCC_COPIES` prints it.
        #[cfg(debug_assertions)]
        {
            let slot = match reason {
                CopyReason::Lowering => 0,
                CopyReason::Fixed => 1,
                CopyReason::Uncoalesced => 2,
                CopyReason::Home => 3,
                CopyReason::Frame => 4,
            };
            COPIES[slot].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        #[cfg(not(debug_assertions))]
        let _ = reason;
        self.prefix_w(from, to);
        self.byte(0x89);
        self.modrm(3, from.0, to);
    }

    /// A constant, in the cheapest form that is *exactly* the value asked for.
    ///
    /// This is the largest single use of code in the whole back end - 37.7% of the bytes over the
    /// corpus, because folding turns initialisers and their address arithmetic into constants - and
    /// 97% of those constants are zero or a byte, so the choice of form is worth more than any pass.
    /// A value comes here canonical for its C type, which is what makes the short forms safe: a `u64`
    /// whose top half is clear is the zero-extension of its low half, so a 32-bit move writes it whole.
    fn mov_imm(&mut self, to: Reg, value: u64) {
        if value == 0 {
            // `xor r32, r32` is two bytes and sets all sixty-four of them. Nothing holds flags across
            // an operation - a comparison computes its answer inside its own encoding - so clearing
            // them here costs nothing. Both halves name `to`, and in `31 /r` the register is in the
            // *modrm* field, so the REX prefix has to be told about it twice: naming an extended
            // register through `B` alone gives `xor r8d, eax`, which is a wrong answer that runs.
            self.prefix(to, to);
            self.byte(0x31);
            self.modrm(3, to.0, to);
        } else if let Ok(immediate) = u32::try_from(value) {
            // `mov r32, imm32` zero-extends: five bytes instead of seven, and the value is unchanged
            // because a non-negative constant's canonical form *is* its zero-extension.
            self.prefix(Reg(0), to);
            self.byte(0xB8 | (to.0 & 7));
            self.bytes(&immediate.to_le_bytes());
        } else if let Ok(immediate) = i32::try_from(value as i64) {
            // `mov r64, imm32` sign-extends, so it holds anything whose pattern survives that
            // extension: every constant that came from a C `int`, and `-1`, and small pointers.
            self.prefix_w(Reg(0), to);
            self.byte(0xC7);
            self.modrm(3, 0, to);
            self.bytes(&immediate.to_le_bytes());
        } else {
            self.prefix_w(Reg(0), to);
            self.byte(0xB8 | (to.0 & 7));
            self.bytes(&value.to_le_bytes());
        }
    }

    /// Say that a variadic call used no vector registers. This back end passes each floating-point
    /// argument in *both* files - the vector register the ABI names and the general register of its
    /// position - so the count in `AL` that makes a callee read the copies is zero, and no vector save
    /// area has to exist at all. `clang` leaves `AL` unspecified at such a call and relies on the same
    /// duplicate; a zero is the same answer made deterministic, which is the difference between
    /// working by luck and working.
    fn no_vector_registers_used(&mut self) {
        self.byte(0xB0); // mov al, imm8
        self.byte(0);
    }

    fn lea(&mut self, to: Reg, offset: i32) {
        self.prefix_w(to, self.base());
        self.byte(0x8D);
        self.memory_operand(to.0, self.base(), offset);
    }

    fn mov_reg_from_memory(&mut self, to: Reg, offset: i32) {
        self.prefix_w(to, self.base());
        self.byte(0x8B);
        self.memory_operand(to.0, self.base(), offset);
    }

    fn mov_memory_from_reg(&mut self, offset: i32, from: Reg) {
        self.mov_memory_from_reg_to(self.base(), offset, from);
    }

    /// The same store, at an offset from a named register: the outgoing argument area is addressed
    /// from `rsp` in a function that moved it, and everything else from the frame's base.
    fn mov_memory_from_reg_to(&mut self, base: Reg, offset: i32, from: Reg) {
        self.prefix_w(from, base);
        self.byte(0x89);
        self.memory_operand(from.0, base, offset);
    }

    /// A `[base + offset]` operand: the smallest displacement form that reaches the offset.
    fn memory_operand(&mut self, reg: u8, base: Reg, offset: i32) {
        let mode = if offset == 0 && base.0 & 7 != 5 {
            0
        } else if i8::try_from(offset).is_ok() {
            1
        } else {
            2
        };
        self.modrm(mode, reg, base);
        if mode == 1 {
            self.byte(offset as i8 as u8);
        } else if mode == 2 {
            self.bytes(&offset.to_le_bytes());
        }
    }

    fn cmp_zero(&mut self, register: Reg) {
        self.prefix_w(Reg(0), register);
        self.byte(0x83);
        self.modrm(3, 7, register);
        self.byte(0);
    }

    /// `sub rsp, bytes`, in the four-byte form or the one-byte form: most frames are small, and six
    /// bytes a function is six bytes over five hundred functions.
    fn sub_rsp(&mut self, bytes: i32) {
        self.adjust_rsp(5, bytes);
    }

    /// The frame, a page at a time: `rsp -= bytes`, touching every page on the way down so the
    /// kernel can commit it (see the call site). The loop is written out with its displacements as
    /// constants rather than through labels, because a label here needs an index, and the lowering
    /// numbers the labels it will use - one taken from the same counter would be its, not ours.
    ///
    /// It is 46 bytes, and the two displacements below are a fact about that number, counted the
    /// way `rel32` is - from the end of the branch that reads it: `jbe` ends at 19 and jumps 24 bytes
    /// to the tail at 43; `jmp` ends at 43 and goes back 37 to the top at 6. `r11` is volatile and the prologue has not begun, so nothing of the caller's
    /// is at risk. One `ALLOC_LARGE` describes the whole sequence, because that is what it adds up
    /// to; the positions in between are not described and cannot be - the loop is a loop. Only a
    /// stack overflow can fault in there, and that ends the process whatever the unwinder is told.
    fn probe_and_allocate(&mut self, bytes: i32) {
        let start = self.code.len();
        self.bytes(&[0x41, 0xBB]); // mov r11d, bytes
        self.bytes(&bytes.to_le_bytes());
        self.bytes(&[0x41, 0x81, 0xFB]); // cmp r11d, PAGE
        self.bytes(&PAGE.to_le_bytes());
        self.bytes(&[0x0F, 0x86]); // jbe tail
        self.bytes(&24i32.to_le_bytes());
        self.bytes(&[0x48, 0x81, 0xEC]); // sub rsp, PAGE
        self.bytes(&PAGE.to_le_bytes());
        self.bytes(&[0x48, 0x83, 0x0C, 0x24, 0x00]); // or qword ptr [rsp], 0 - the touch
        self.bytes(&[0x41, 0x81, 0xEB]); // sub r11d, PAGE
        self.bytes(&PAGE.to_le_bytes());
        self.bytes(&[0xE9]); // jmp loop
        self.bytes(&(-37i32).to_le_bytes());
        self.bytes(&[0x4C, 0x29, 0xDC]); // sub rsp, r11
        debug_assert_eq!(
            self.code.len() - start,
            46,
            "the displacements above are now wrong"
        );
    }

    /// What the pushes move `rsp` by, which is the part of `frame` the subtraction does not have to.
    /// The register the frame is addressed from: `rbp` when the body moves `rsp`, `rsp` otherwise.
    /// Both point at the same byte, so every offset in the frame is the same number either way.
    fn base(&self) -> Reg {
        if self.frame_pointer {
            Reg::RBP
        } else {
            Reg::RSP
        }
    }

    /// Where an outgoing stack argument goes, as an offset from what `argument_register()` names. A
    /// function with no frame pointer keeps its home area at a fixed offset in the frame, which is
    /// where `rsp` already is; one with a frame pointer moved `rsp` down for the call, so the area is
    /// just above it.
    /// The register the outgoing area is addressed from.
    fn argument_register(&self) -> Reg {
        if self.frame_pointer {
            Reg::RSP
        } else {
            self.base()
        }
    }

    fn pushed(&self) -> i32 {
        8 * (self.allocation.saved.len() + usize::from(self.frame_pointer)) as i32
    }

    /// `push r64`: one byte for the first eight registers, two for the rest, and it does the
    /// bookkeeping - `rsp` moves, which is why the frame's subtraction is that much shorter.
    fn push(&mut self, register: Reg) {
        self.prefix(Reg(0), register);
        self.byte(0x50 | (register.0 & 7));
    }

    /// `pop r64`, the same in reverse.
    fn pop(&mut self, register: Reg) {
        self.prefix(Reg(0), register);
        self.byte(0x58 | (register.0 & 7));
    }

    /// `add rsp, bytes`, likewise.
    fn add_rsp(&mut self, bytes: i32) {
        self.adjust_rsp(0, bytes);
    }

    /// `83 /ext ib` when the amount fits in a signed byte, `81 /ext id` otherwise: the same
    /// instruction, and the assembler this back end writes for itself takes the shorter form.
    fn adjust_rsp(&mut self, extension: u8, bytes: i32) {
        self.prefix_w(Reg(0), self.base());
        if let Ok(small) = i8::try_from(bytes) {
            self.byte(0x83);
            self.modrm(3, extension, Reg::RSP);
            self.byte(small as u8);
        } else {
            self.byte(0x81);
            self.modrm(3, extension, Reg::RSP);
            self.bytes(&bytes.to_le_bytes());
        }
    }

    /// Read `size` bytes at `base + offset`, widened to 64 bits, with the sign the C type has.
    fn load_widened(&mut self, to: Reg, base: Reg, offset: i32, size: u8, signed: bool) {
        match (size, signed) {
            (1, false) => self.widen(to, base, offset, &[0x0F, 0xB6]),
            (1, true) => self.widen(to, base, offset, &[0x0F, 0xBE]),
            (2, false) => self.widen(to, base, offset, &[0x0F, 0xB7]),
            (2, true) => self.widen(to, base, offset, &[0x0F, 0xBF]),
            (4, true) => self.widen(to, base, offset, &[0x63]),
            (4, false) => {
                // A 32-bit load zeroes the upper half, which is the canonical unsigned form.
                self.prefix(to, base);
                self.byte(0x8B);
                self.memory_operand(to.0, base, offset);
            }
            (8, _) => {
                self.prefix_w(to, base);
                self.byte(0x8B);
                self.memory_operand(to.0, base, offset);
            }
            (other, _) => unreachable!("a {other}-byte load"),
        }
    }

    fn widen(&mut self, to: Reg, base: Reg, offset: i32, opcode: &[u8]) {
        self.prefix_w(to, base);
        self.bytes(opcode);
        self.memory_operand(to.0, base, offset);
    }

    /// Write the low `size` bytes of `value` at `base + offset`.
    ///
    /// A one-byte store needs a REX prefix more often than the others: without one, register
    /// numbers four to seven are `ah`, `ch`, `dh` and `bh`, and only with one are they `spl`,
    /// `bpl`, `sil` and `dil`. Writing `sil` without it stores the wrong byte, silently.
    fn store_narrowed(&mut self, base: Reg, offset: i32, value: Reg, size: u8) {
        match size {
            2 => {
                self.byte(0x66);
                self.prefix(value, base);
            }
            1 => {
                if value.0 >= 4 || base.0 >= 8 {
                    self.rex_byte(value, base);
                }
            }
            4 => self.prefix(value, base),
            _ => self.prefix_w(value, base),
        }
        self.byte(if size == 1 { 0x88 } else { 0x89 });
        self.memory_operand(value.0, base, offset);
    }

    /// Truncate to `size` bytes and extend back to 64 bits, with the type's sign.
    fn canonicalise(&mut self, register: Reg, size: u8, signed: bool) {
        match (size, signed) {
            (8, _) => {}
            (4, false) => {
                // `mov eax, eax` zeroes the upper 32 bits and touches nothing else.
                self.prefix(register, register);
                self.byte(0x89);
                self.modrm(3, register.0, register);
            }
            (4, true) => self.widen_reg(register, &[0x63]),
            (2, false) => self.widen_reg(register, &[0x0F, 0xB7]),
            (2, true) => self.widen_reg(register, &[0x0F, 0xBF]),
            (1, false) => self.widen_reg(register, &[0x0F, 0xB6]),
            (1, true) => self.widen_reg(register, &[0x0F, 0xBE]),
            (other, _) => unreachable!("canonicalising {other} bytes"),
        }
    }

    fn widen_reg(&mut self, register: Reg, opcode: &[u8]) {
        self.prefix_w(register, register);
        self.bytes(opcode);
        self.modrm(3, register.0, register);
    }

    /// The REX prefix for a 64-bit operation whose result goes in `reg` and whose memory operand
    /// uses `base`. The high bits of an extended register are the only other thing in it.
    fn prefix_w(&mut self, reg: Reg, base: Reg) {
        self.byte(0x48 | ((reg.0 >> 3) << 2) | (base.0 >> 3));
    }

    /// The prefix for an operation of this width: `REX.W` for a 64-bit one, and none for a 32-bit one.
    ///
    /// **A 32-bit operation written with the 64-bit form is not merely a wasted byte.** It leaves bits
    /// 32-63 of the result alone, so every one of these operations used to be followed by a
    /// `mov %eax,%eax` from `canonicalise` to clean the upper half - and the operation itself carries a
    /// `REX.W`. `mix`'s loop body paid six of those moves per iteration, and the arithmetic was
    /// 64-bit in the bytes while the operation said `size: 4` (`M185`). A 32-bit write clears bits
    /// 32-63 by itself, which *is* the zero extension.
    ///
    /// Narrower than four bytes is deliberately not handled here: a 16-bit or 8-bit operation leaves
    /// the rest of the register alone, so it needs its `canonicalise` and there is nothing to gain.
    fn prefix_for(&mut self, size: u8, reg: Reg, base: Reg) {
        if size == 4 {
            self.prefix(reg, base);
        } else {
            self.prefix_w(reg, base);
        }
    }

    /// The zero extension an operation of this width leaves for its caller to do - **one place, because
    /// eight sites asked the same question and each was repeating this paragraph**.
    ///
    /// **A 32-bit write clears bits 32-63 by itself, which is the zero extension**, so an unsigned
    /// 32-bit operation needs nothing after it: `add %ebx, …` already leaves the canonical form in the
    /// register. A *signed* 32-bit value does need the move, because its canonical form is
    /// sign-extended, which a 32-bit write does not produce. A narrower write leaves the rest of the
    /// register alone and always needs it.
    fn extend_after_write(&mut self, register: Reg, size: u8, signed: bool) {
        if size != 4 || signed {
            self.canonicalise(register, size, signed);
        }
    }

    /// The same for a 32-bit operation, which needs a prefix only to name an extended register.
    fn prefix(&mut self, reg: Reg, base: Reg) {
        if reg.0 >= 8 || base.0 >= 8 {
            self.rex_byte(reg, base);
        }
    }

    /// A REX prefix with no 64-bit bit: the only way to name `spl`, `bpl`, `sil` or `dil`.
    fn rex_byte(&mut self, reg: Reg, base: Reg) {
        self.byte(0x40 | ((reg.0 >> 3) << 2) | (base.0 >> 3));
    }
}

/// The `/ext` field of the `81`/`83` group for an operation that has one, or `None` for one whose
/// encoding has no immediate field: `mul` is the two-operand `0F AF`, and a shift's count is a
/// register.
///
/// The lowering asks this same question when it decides whether a constant may travel inside the
/// instruction instead of being materialised. One answer, so the two cannot disagree about which
/// operations the encoder can be asked for.
/// Whether a multiply's constant fits the immediate field of `imul`.
///
/// **A different rule from [`immediate_extension`]**, because `imul` is not in the `81` group: its
/// immediate is `69 /r id`, and in 64-bit mode that `id` is sign-extended - so a 32-bit product may use
/// every bit pattern (`0xFFFFFFFF` is `imul $-1`), while a 64-bit product may only use a value that
/// survives the sign extension. The lowering asks this before eliding the constant's `Const`, which is
/// the trap `M179` recorded for shifts: the elision and the encoding must agree about what fits.
pub(crate) fn multiply_immediate_fits(value: u64, size: u8) -> bool {
    match size {
        8 => i64::from(value as i32) == value as i64,
        _ => value <= u64::from(u32::MAX),
    }
}

/// Whether a shift count fits the `imm8` field of `C1 /digit ib`.
///
/// **One rule, two callers**: the lowering decides with it whether to write the count into the
/// instruction, and `carried_constants` decides with it whether the count's `Const` may be *elided* at
/// all. They disagreed once - the elision said "carryable" for any constant, the lowering refused a
/// count past a byte - and the result was a shift reading a register nothing had defined. The corpus
/// never shifted by 300; the review did.
pub(crate) fn shift_count_fits(count: u64) -> bool {
    count < 256
}

pub(crate) fn immediate_extension(op: BinOp) -> Option<u8> {
    match op {
        BinOp::Add => Some(0),
        BinOp::Or => Some(1),
        BinOp::And => Some(4),
        BinOp::Sub => Some(5),
        BinOp::Xor => Some(6),
        _ => None,
    }
}

/// The `0F 5x` opcode of a floating-point operation: the same for both widths, which the mandatory
/// prefix chooses.
fn float_opcode(op: BinOp) -> u8 {
    match op {
        BinOp::Add => 0x58,
        BinOp::Mul => 0x59,
        BinOp::Sub => 0x5C,
        BinOp::Div => 0x5E,
        other => unreachable!("{other:?} is not a floating-point operation"),
    }
}

/// The condition code `setcc` and `jcc` use for a comparison.
fn condition_code(op: crate::cir::CmpOp, signed: bool) -> u8 {
    use crate::cir::CmpOp;
    match (op, signed) {
        (CmpOp::Eq, _) => 4,
        (CmpOp::Ne, _) => 5,
        (CmpOp::Less, true) => 12,
        (CmpOp::Less, false) => 2,
        (CmpOp::LessEqual, true) => 14,
        (CmpOp::LessEqual, false) => 6,
        (CmpOp::Greater, true) => 15,
        (CmpOp::Greater, false) => 7,
        (CmpOp::GreaterEqual, true) => 13,
        (CmpOp::GreaterEqual, false) => 3,
    }
}
