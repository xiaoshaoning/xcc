//! This compiler's own x86-64 back end: `cir` to machine instructions, an allocator, and a COFF
//! object, with no Cranelift under it.
//!
//! ADR-001 section 9 asked for a seam that a second back end could be dropped into; this is it,
//! and ADR-008 is the record of why it is shaped this way. What is here is a **slice**: integer
//! code with frames, calls and control flow. Everything else - floating point, function pointers,
//! aggregates by value, globals - refuses with the reason and the source span, so a program this
//! back end cannot compile says so instead of running differently from the same program at level 0.
//!
//! Five files, each hiding one decision:
//!
//! - [`lower`] turns `cir` into three-address operations on virtual registers, and decides the
//!   frame's shape: what lives in memory (block parameters, locals whose address escapes) and what
//!   is merely canonical in a register.
//! - [`regalloc`] is linear scan over live intervals computed from the control-flow graph. Only
//!   callee-saved registers are allocated, so a value is safe across a call for free; the ceiling
//!   that buys (seven registers, and a spill for the eighth) is written down rather than hidden.
//! - [`encode`] is the assembler: x86-64 machine code for the closed set of operations above, with
//!   the two passes a jump needs. It reads an operation's virtual registers through the allocation,
//!   so the only registers it names are the allocation's and its own scratch.
//! - [`coff`] is the object file: one `.text`, function symbols, and the relocations a call needs.
//! - this file is the seam: refusal type, the entry point, and the tests that say the seam fits.

pub(crate) mod codeview;
pub(crate) mod coff;
pub(crate) mod coff_read;
pub(crate) mod dwarf;
pub(crate) mod encode;
pub(crate) mod load;
pub(crate) mod lower;
pub(crate) mod pe;
pub(crate) mod regalloc;

use crate::cir::BinOp;
use crate::cir::CmpOp;
use crate::cir::Segment;
use crate::diag::Span;

use regalloc::Reg;

/// Why this back end cannot compile something yet. Not a compiler bug: a documented gap, refused
/// with the expression that asked for it, so the caller fixes the program rather than the compiler.
#[derive(Debug)]
pub(crate) struct NotYet {
    /// What is not lowered.
    pub message: String,
    /// Where in the source it is.
    pub span: Span,
}

impl std::fmt::Display for NotYet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// The registers one function's code may use, decided by what the function contains.
///
/// This is the one place that knows which registers the instruction set fixes for what - `rcx` is a
/// shift's count and the first argument, `rdx` a division's high half and the second, `rax` a
/// comparison's result and the return value - so a function that does none of those things can lend
/// the registers out instead of leaving them idle, and one that does keeps them to itself.
pub(crate) struct Registers {
    /// The general registers the allocator may give to integer values, in the order it prefers them.
    pub integer: Vec<Reg>,
    /// The same for floating-point values. A separate field, not a separate decision: the reasons to
    /// exclude a register are the ones below, applied to both files at once.
    pub float: Vec<Reg>,
    /// Two registers the encoder may clobber while it works, never given to a value.
    pub scratch: [Reg; 2],
}

/// The general registers the first four arguments arrive in, by position.
pub(crate) const ARGUMENT_REGISTERS: [Reg; ARGUMENT_COUNT] = [Reg(1), Reg(2), Reg(8), Reg(9)];

/// The vector registers the first four arguments arrive in, by the same position: the two files are
/// counted separately, so position 1 puts an `int` in `rdx` and a `double` in `xmm1`.
pub(crate) const FLOAT_ARGUMENTS: [Reg; ARGUMENT_COUNT] = [Reg(0), Reg(1), Reg(2), Reg(3)];

/// A caller-saved pool minus the registers a parameter arrives in. A pool that loses every register
/// to the arguments falls back to the callee-saved one: two `mov`s are cheaper than the spill that
/// would otherwise follow, and no argument arrives in a callee-saved register.
/// The registers a leaf may use: the caller-saved ones first, then the callee-saved ones.
///
/// It used to hand out the callee-saved set only when the caller-saved pool came out **empty**, which
/// is a cliff with a real cost: `mix` - a leaf whose `state >> 13` makes `shifts_or_divides` true, so
/// the pool is `[r8, r9]` and the scratch pair takes `r10`/`r11` - had **two registers** for two
/// loop-carried variables and every temporary in the body. The parameters were spilled to keep the
/// temporaries (`M182`), which is the worst possible trade: a temporary is live for three
/// instructions, a loop variable across the whole loop.
///
/// Handing out both sets costs nothing that was not already paid: the prologue saves exactly the
/// callee-saved registers the allocator *uses* (`Allocation::saved`), so a set that is offered and not
/// taken is free - which is why the cliff can go and the decision can become "take one when you need
/// one". `regalloc` sorts the free list caller-saved-first so that is what happens.
fn spare_registers(pool: &[Reg], arriving: &[Reg], callee_saved: &[Reg]) -> Vec<Reg> {
    let mut registers: Vec<Reg> = pool
        .iter()
        .copied()
        .filter(|register| !arriving.contains(register))
        .collect();
    for register in callee_saved {
        if !registers.contains(register) {
            registers.push(*register);
        }
    }
    registers
}

impl MachineFunction {
    /// The registers this function's code may use. A call makes the caller-saved registers useless
    /// (a call destroys them) and the callee-saved ones free (a call preserves them); a function
    /// that calls nothing has the opposite trade, and it is worth taking because the saves are then
    /// two `mov`s each that nothing needs.
    pub(crate) fn registers(&self) -> Registers {
        let shifts_or_divides = self
            .blocks
            .iter()
            .flat_map(|block| &block.ops)
            .any(|op| matches!(op, Op::Shift { .. } | Op::Divide { .. }));
        // `rax` is never allocatable: a comparison writes its low byte, a division its whole width,
        // and the return value goes there. It is the spare the encoder computes a spilled result in.
        //
        // So is every register a parameter arrives in, and for a sharper reason: the prologue moves a
        // parameter into the register the allocator chose, and that move can destroy a *later*
        // parameter that arrived in the same register and has not been read yet. `f(int a, double b,
        // int c, double d)` is the case that found this - `b` given `xmm3`, where `d` was waiting.
        // Counting the arguments that arrive and dropping those registers covers both files with one
        // rule; two per-class thresholds is how the float half of it was missed twice.
        let arriving = self.param_count.min(ARGUMENT_COUNT);
        if self.makes_call {
            // A call destroys every caller-saved register, so only the callee-saved ones are usable -
            // and no argument arrives in one, so nothing has to be filtered. The price is a `mov` to
            // save and another to restore, once per register the function actually touches.
            return Registers {
                integer: regalloc::CALLEE_SAVED.to_vec(),
                float: regalloc::CALLEE_SAVED_FLOATS.to_vec(),
                scratch: [Reg(10), Reg(11)],
            };
        }
        // A function that calls nothing keeps the caller-saved registers instead, because the saves
        // they would cost are `mov`s nothing needs. `rcx` and `rdx` are lent out only when nothing
        // fixes them: a shift's count is `rcx` and a division's high half is `rdx`, and then they are
        // the scratch pair instead.
        let (integer_pool, scratch) = if shifts_or_divides {
            (&regalloc::CALLER_SAVED[..2], [Reg(10), Reg(11)])
        } else {
            (&regalloc::CALLER_SAVED[..], [Reg(1), Reg(2)])
        };
        Registers {
            integer: spare_registers(
                integer_pool,
                &ARGUMENT_REGISTERS[..arriving],
                &regalloc::CALLEE_SAVED,
            ),
            float: spare_registers(
                &regalloc::FLOAT_REGISTERS,
                &FLOAT_ARGUMENTS[..arriving],
                &regalloc::CALLEE_SAVED_FLOATS,
            ),
            scratch,
        }
    }
}

/// How many integer arguments Win64 passes in registers. One place, because every module needs the
/// number: the encoder names the registers and reads the rest from the stack, and the register plan
/// keeps the argument registers out of the allocatable set for a function that takes more.
pub(crate) const ARGUMENT_COUNT: usize = 4;

/// Which register file a value lives in. x86-64 has two, and a value belongs to exactly one: a float
/// is never in a general register, an integer never in an XMM one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    /// An integer or a pointer, in a general-purpose register.
    Integer,
    /// A `float` or a `double`, in an XMM register.
    Float,
}

/// A virtual register: one per value, and one per temporary this back end needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct VReg(pub u32);

/// One machine operation. Every operand is a virtual register; the allocator gives each a register
/// or a frame slot, and the encoder never sees a virtual register at all.
#[derive(Debug, Clone)]
pub(crate) enum Op {
    /// A 64-bit constant, already canonical for its C type.
    Const { dst: VReg, value: u64 },
    /// An argument. Win64 gives the first four *positions* a register each - the position picks the
    /// register, and the argument's class picks which of the two files it is in, so `f(int, double)`
    /// has its `int` in `rcx` and its `double` in `xmm1`. The fifth position onwards goes in the
    /// caller's outgoing area whatever its class.
    Incoming {
        dst: VReg,
        /// The argument's position among the parameters, which is its index into *both* argument
        /// files at once - 0 is `rcx` or `xmm0`, 1 is `rdx` or `xmm1` - or, when `on_stack`, the
        /// outgoing slot it was written to.
        slot: u8,
        /// The register file it belongs to, which decides the register and how it is moved.
        class: Class,
        /// Whether the caller pushed it.
        on_stack: bool,
        size: u8,
        signed: bool,
    },
    /// The address of a frame slot: `lea`.
    LocalAddress { dst: VReg, offset: i32 },
    /// Bytes taken off `rsp` at *run* time, for a variable-length array or an `alloca`: `sub rsp, n`,
    /// then the value of `rsp` is the address. The function's frame is addressed from `rbp` from the
    /// first of these on, so the second one moves `rsp` alone.
    ///
    /// `ponytail:` no page probe. A run-time size cannot be walked a page at a time the way a constant
    /// frame is, so a request larger than the stack's committed region faults instead of growing the
    /// stack; the fix is a probe loop here, and it costs nothing until someone asks for a megabyte.
    StackAlloc { dst: VReg, size: VReg },
    /// The stack pointer as a value: where the frame ends now.
    StackMark { dst: VReg },
    /// Put the stack pointer back where a mark found it.
    StackRestore { mark: VReg },
    /// The address of a symbol, by its link name: `lea` with a displacement the object file's
    /// relocation fills in. A string literal, a global object and - since function pointers - a
    /// function are all a name the linker resolves to an address.
    SymbolAddress { dst: VReg, symbol: String },
    /// A read of a segment-relative word: `mov rax, gs:[offset]`. The machine has one instruction
    /// for it, and the SDK's `__readgsqword` family is that instruction - which is how the thread
    /// environment block is reached, and therefore how `GetLastError` and `NtCurrentTeb` work.
    SegmentRead {
        dst: VReg,
        segment: Segment,
        /// The register holding the byte offset into the segment, and the constant part of it: a
        /// constant offset folds into the displacement, which is what `gs:[0x30]` writes.
        base: VReg,
        offset: i32,
        size: u8,
    },
    /// `mfence`: every access before it is complete before any access after it.
    ///
    /// Two names reach it, and neither is a function: the Windows SDK's `<um/winnt.h>` defines
    /// `MemoryBarrier()` as `__faststorefence` - an MSVC *intrinsic*, so it has no body in any
    /// library and sqlite's Windows layer calls it - and this compiler's own `<x86intrin.h>` spells
    /// the same instruction `_mm_mfence`. `__faststorefence` promises less (it orders stores);
    /// ordering loads too is never weaker, and it is one byte of instruction either way.
    Fence,
    /// A compare-and-swap at `[pointer]`, of `size` bytes: if the object equals `expected` it
    /// becomes `desired`, and `dst` is the value read - which equals `expected` exactly when the
    /// swap happened. The one machine operation atomic arithmetic is built from; everything else is
    /// a loop of these in C (`crates/xcc-crt/src/main.c`).
    AtomicCas {
        dst: VReg,
        pointer: Operand,
        expected: Operand,
        desired: Operand,
        size: u8,
    },
    /// The address of a *thread-local* object: not a `lea`, because there is no single address to
    /// load. The runtime keeps one block per thread and hands out this object's cell in it; the
    /// linker decides where in that block the object sits, and writes that offset into a word the
    /// sequence below reads. Nothing here sizes the object: the block's template does, once, for
    /// all of them.
    ThreadAddress { dst: VReg, symbol: String },
    /// Read eight bytes of a frame slot, which is how a block parameter arrives.
    LoadLocal { dst: VReg, offset: i32 },
    /// Write eight bytes of a frame slot, which is how an edge passes them.
    StoreLocal { offset: i32, src: VReg },
    /// Read `size` bytes at `base + offset`, widened to 64 bits.
    LoadMemory {
        dst: VReg,
        base: VReg,
        offset: i32,
        size: u8,
        signed: bool,
    },
    /// Write the low `size` bytes of `src` at `base + offset`.
    StoreMemory {
        base: VReg,
        offset: i32,
        src: VReg,
        size: u8,
    },
    /// Two values, one operation, in 64 bits; the result is canonicalised to `size`.
    Binary {
        dst: VReg,
        op: BinOp,
        left: VReg,
        right: Operand,
        size: u8,
        signed: bool,
    },
    /// `<<`, or a right shift that is arithmetic or logical by the operand's type.
    ///
    /// **The count is an [`Operand`]**, so a constant count is `shl $n, reg` and a computed one is
    /// `shl %cl, reg`. It used to be a register unconditionally, which made `x >> 13` cost a `mov` to
    /// materialise the 13 and another to move it to `%cl` - two instructions per shift in a hot loop,
    /// found when level 2 was measured against `clang -O0` and lost by 28% on a mixing loop.
    Shift {
        dst: VReg,
        left: VReg,
        right: Operand,
        right_signed: bool,
        left_shift: bool,
        size: u8,
        signed: bool,
    },
    /// `/` or `%`, which x86 splits between `rax` and `rdx`.
    Divide {
        dst: VReg,
        left: VReg,
        right: VReg,
        remainder: bool,
        signed: bool,
        size: u8,
    },
    /// `va_start`: the address of the first argument that is not a parameter. `skip` counts those
    /// parameters, and the caller's home area holds the first four arguments, so it is one `lea`.
    VaStart { dst: VReg, skip: u8 },
    /// `va_arg`: read the type at the list's address. The step is the front end's store to the list,
    /// so this is a load and nothing else.
    VaArg {
        dst: VReg,
        list: VReg,
        size: u8,
        signed: bool,
        /// Which register file the value lands in. Win64 duplicates a variadic `double` into a
        /// general-purpose register precisely so a walk like this one can find it, so the read is the
        /// same eight bytes and only the file differs.
        class: Class,
    },
    /// Unary `-` or `~`.
    Unary {
        dst: VReg,
        src: VReg,
        negate: bool,
        size: u8,
        signed: bool,
    },
    /// A comparison, giving 1 or 0 in an `int`: `setcc` and a move.
    Compare {
        dst: VReg,
        op: CmpOp,
        left: VReg,
        right: Operand,
        /// **The operands' width**, which the encoder needs: a 32-bit `cmp` compares the low half and
        /// leaves the upper half alone, a 64-bit one does not. Without it the encoder had to assume the
        /// canonical 64 - and a 32-bit value is only canonical because something widened it first, which
        /// is the `movslq` column the census counted at 5.4x `clang -O0` (`M212`).
        size: u8,
        signed: bool,
    },
    /// Truncate to `size` and extend back to 64 bits, which is all a C conversion of integers is
    /// once values are canonical.
    Canonical {
        dst: VReg,
        src: VReg,
        size: u8,
        signed: bool,
    },
    /// Two floating-point values, one operation: `+`, `-`, `*` or `/`, in the type's own width.
    FloatBinary {
        dst: VReg,
        op: BinOp,
        left: VReg,
        right: VReg,
        /// 4 for `float`, 8 for `double`.
        size: u8,
    },
    /// A floating-point comparison, giving 1 or 0 in an `int` - so the answer lands in a general
    /// register, because that is the register C's answer belongs in.
    FloatCompare {
        dst: VReg,
        op: CmpOp,
        left: VReg,
        right: VReg,
        size: u8,
    },
    /// Load a floating-point constant into a register; its bits travel through a general register.
    FloatConst { dst: VReg, bits: u64, size: u8 },
    /// Convert between the two floating widths, or between a float and an integer.
    FloatConvert {
        dst: VReg,
        src: VReg,
        from: Class,
        to: Class,
        /// The source's width and the destination's, in bytes.
        from_size: u8,
        to_size: u8,
        /// Whether the source is signed: an integer's sign for `int`-to-float, the float's for
        /// `float`-to-`int`, where it chooses between the signed and unsigned conversions.
        signed: bool,
    },
    /// Read a floating-point value from memory.
    LoadFloat {
        dst: VReg,
        base: VReg,
        offset: i32,
        size: u8,
    },
    /// Write one.
    StoreFloat {
        base: VReg,
        offset: i32,
        src: VReg,
        size: u8,
    },
    /// Call through a pointer: `call r/m`, with the same argument placement as a direct call and the
    /// target in a register. This is how a function pointer is called (C99 6.5.2.2p1).
    CallIndirect {
        dst: Option<VReg>,
        /// The pointer being called.
        callee: VReg,
        args: Vec<VReg>,
        size: u8,
        signed: bool,
        /// See `Call`: a variadic call through a pointer duplicates its float arguments the same way.
        variadic: bool,
    },
    /// Call a function by name: `call rel32`. The first four arguments go in registers, moved there
    /// directly - see `place_arguments` for why two of them can never be in each other's way - and
    /// the rest go in the function's outgoing slots, which is what the frame reserves them for.
    Call {
        dst: Option<VReg>,
        name: String,
        args: Vec<VReg>,
        size: u8,
        signed: bool,
        /// Whether the call passes more arguments than the callee declares. A variadic call also
        /// duplicates each floating-point argument into the general register of its position, and
        /// answers `AL` - Win64's count of the vector registers the call used - with zero, so that a
        /// callee reads the general registers, where the copies are.
        variadic: bool,
    },
}

/// What an operation computes with: a value in a register, or a constant it can carry itself.
///
/// The corpus puts a third of its bytes into materialising constants - `mov r32, imm32` for a value a
/// `cmp` or an `add` could hold in the instruction - and 62% of those constants are read exactly once,
/// by exactly such an operation. Saying "an operand is a register **or** a constant" makes that
/// expressible once, and makes every use site say which it handles: the alternative, a register that
/// nothing ever defines, is a wrong answer waiting for a reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operand {
    /// A value in a register.
    Value(VReg),
    /// A constant, as it would be materialised: canonical for its C type.
    Immediate(u64),
}

impl Operand {
    /// The register this operand reads, if it reads one.
    pub(crate) fn register(self) -> Option<VReg> {
        match self {
            Operand::Value(value) => Some(value),
            Operand::Immediate(_) => None,
        }
    }
}

impl Op {
    /// The virtual register this operation defines, if it defines one.
    pub(crate) fn defined(&self) -> Option<VReg> {
        match self {
            Op::Const { dst, .. }
            | Op::Incoming { dst, .. }
            | Op::LocalAddress { dst, .. }
            | Op::SymbolAddress { dst, .. }
            | Op::ThreadAddress { dst, .. }
            | Op::AtomicCas { dst, .. }
            | Op::SegmentRead { dst, .. }
            | Op::LoadLocal { dst, .. }
            | Op::LoadMemory { dst, .. }
            | Op::Binary { dst, .. }
            | Op::Shift { dst, .. }
            | Op::Divide { dst, .. }
            | Op::Unary { dst, .. }
            | Op::VaStart { dst, .. }
            | Op::VaArg { dst, .. }
            | Op::Compare { dst, .. }
            | Op::FloatBinary { dst, .. }
            | Op::FloatCompare { dst, .. }
            | Op::FloatConst { dst, .. }
            | Op::FloatConvert { dst, .. }
            | Op::LoadFloat { dst, .. }
            | Op::StackAlloc { dst, .. }
            | Op::Canonical { dst, .. }
            | Op::StackMark { dst } => Some(*dst),
            Op::Call { dst, .. } | Op::CallIndirect { dst, .. } => *dst,
            Op::StoreLocal { .. }
            | Op::StoreMemory { .. }
            | Op::StoreFloat { .. }
            | Op::StackRestore { .. }
            | Op::Fence => None,
        }
    }

    /// The virtual registers this operation reads, in order.
    /// **Walk the values this operation reads**, the machine-layer twin of `cir::Inst::each_operand`
    /// and for the same reason: `operands()` builds a `Vec`, and the allocator asks every operation
    /// several times - for its uses, its definitions, its live range - so a vector apiece was the
    /// largest single cost in `regalloc` (`M197`: 1 157 allocations per function, 30% of the compile).
    ///
    /// The comments below are the ones `operands()` carried, kept where the fact is: an operand the
    /// allocator does not know about ends its live range at that instruction, and the register is
    /// handed to whatever the operation *defines*.
    pub(crate) fn each_operand(&self, mut visit: impl FnMut(VReg)) {
        match self {
            Op::Const { .. }
            | Op::Incoming { .. }
            | Op::LocalAddress { .. }
            | Op::SymbolAddress { .. }
            | Op::ThreadAddress { .. }
            | Op::LoadLocal { .. }
            | Op::Fence
            | Op::StackMark { .. }
            | Op::FloatConst { .. }
            | Op::VaStart { .. } => {}
            // The offset is a register the read *uses*: an operand the allocator does not know about
            // ends its live range here, and the register is handed to `dst` - a read from wherever the
            // destination landed.
            Op::SegmentRead { base, .. } => visit(*base),
            // The size is computed at run time and read here; the address it produces is `dst`.
            Op::StackAlloc { size, .. } => visit(*size),
            Op::StackRestore { mark } => visit(*mark),
            Op::AtomicCas {
                pointer,
                expected,
                desired,
                ..
            } => {
                // All three, and `expected` is the one that is easy to forget: leaving it out ended
                // its live range here, so the allocator handed its frame slot to another value - and
                // the loop compared the value it had just read with itself, which always looked like
                // a successful swap. Single-threaded that is invisible, because the first swap *does*
                // succeed; two threads lost half their increments.
                for value in [pointer, expected, desired] {
                    if let Some(register) = value.register() {
                        visit(register);
                    }
                }
            }
            Op::StoreLocal { src, .. } => visit(*src),
            Op::LoadMemory { base, .. } | Op::LoadFloat { base, .. } => visit(*base),
            Op::StoreMemory { base, src, .. } | Op::StoreFloat { base, src, .. } => {
                visit(*base);
                visit(*src);
            }
            Op::Binary { left, right, .. }
            | Op::Compare { left, right, .. }
            | Op::Shift { left, right, .. } => {
                visit(*left);
                if let Some(register) = right.register() {
                    visit(register);
                }
            }
            Op::Divide { left, right, .. }
            | Op::FloatBinary { left, right, .. }
            | Op::FloatCompare { left, right, .. } => {
                visit(*left);
                visit(*right);
            }
            Op::FloatConvert { src, .. }
            | Op::Unary { src, .. }
            | Op::Canonical { src, .. }
            | Op::VaArg { list: src, .. } => visit(*src),
            Op::Call { args, .. } => {
                for arg in args {
                    visit(*arg);
                }
            }
            Op::CallIndirect { callee, args, .. } => {
                visit(*callee);
                for arg in args {
                    visit(*arg);
                }
            }
        }
    }
}

/// Whether an operation writes `rax`, which is where a function returns its value, and the one
/// register a value may not share. The three that do are the ones the instruction set fixes: a
/// comparison's low byte, a division's dividend and high half, and a call's result.
fn writes_rax(op: &Op) -> bool {
    matches!(
        op,
        // The four that need the accumulator by the instruction set's choice...
        Op::Compare { .. } | Op::Divide { .. } | Op::Call { .. } | Op::CallIndirect { .. }
        // ...and the three that need it because this compiler wrote them: `lock cmpxchg` compares
        // against `rax` and leaves the value it read there; a segment read is `mov rax, gs:[..]`;
        // and the thread-local lookup is a call this back end emits rather than an `Op::Call`.
        | Op::AtomicCas { .. }
        | Op::SegmentRead { .. }
        | Op::ThreadAddress { .. }
    )
}

/// The value an operation copies, if it copies one: the operand its result is computed from. The
/// allocator uses this to put the two in one register and emit no `mov` at all.
fn hint_source(op: &Op) -> Option<VReg> {
    match op {
        Op::Binary { left, .. } | Op::Shift { left, .. } | Op::Unary { src: left, .. } => {
            Some(*left)
        }
        Op::Canonical { src, .. } => Some(*src),
        _ => None,
    }
}

/// How a block ends.
#[derive(Debug, Clone)]
pub(crate) enum BlockTerm {
    /// Leave the function, with the value in `rax`.
    Return(Option<VReg>),
    /// Continue at another block, by index in layout order.
    Jump(usize),
    /// Two ways out; the condition is non-zero or zero.
    Branch {
        condition: VReg,
        then: usize,
        otherwise: usize,
    },
    /// Two ways out, decided by comparing two values. The same thing as `Branch` on a comparison's
    /// answer, but the answer is never materialised: 45% of the comparisons in the corpus are read by
    /// nothing but a branch, and computing `setcc`, widening it and testing it again costs about seven
    /// bytes each where `cmp` and a `jcc` cost two instructions between them.
    BranchCompare {
        op: crate::cir::CmpOp,
        left: VReg,
        right: Operand,
        /// The operands' width, for the same reason `Op::Compare` carries one.
        size: u8,
        signed: bool,
        then: usize,
        otherwise: usize,
    },
    /// Nothing follows.
    Unreachable,
}

impl BlockTerm {
    /// The virtual registers the terminator reads.
    pub(crate) fn operands(&self) -> Vec<VReg> {
        match self {
            BlockTerm::Return(Some(value)) => vec![*value],
            BlockTerm::Return(None) | BlockTerm::Jump(_) | BlockTerm::Unreachable => Vec::new(),
            BlockTerm::Branch { condition, .. } => vec![*condition],
            BlockTerm::BranchCompare { left, right, .. } => {
                let mut read = vec![*left];
                read.extend(right.register());
                read
            }
        }
    }
}

/// One block in machine form.
#[derive(Debug)]
pub(crate) struct MachineBlock {
    /// What happens, in order.
    pub ops: Vec<Op>,
    /// Where in the source each of those came from, one per operation.
    ///
    /// A parallel vector rather than a span inside every `Op`: the alternative is wrapping sixty
    /// variants in `(Span, Op)` to protect one invariant, and the invariant is one assertion. The
    /// encoder turns these into a line table - the address of each operation and the line it was
    /// written on - which is what lets a fault say `sqlite3.c:130549` instead of `+0x129e2d`.
    pub spans: Vec<Span>,
    /// How it ends.
    pub term: BlockTerm,
}

/// One function in machine form, before allocation.
#[derive(Debug)]
pub(crate) struct MachineFunction {
    /// Its link name.
    pub name: String,
    /// Whether the name is visible outside this translation unit: what a `static` function is not.
    pub external: bool,
    /// Bytes of frame the lowering needed, block parameters included; spills are added after.
    pub frame_bytes: i32,
    /// How many argument *slots* the widest call in this function pushes on the stack: everything
    /// beyond the fourth, eight bytes each. The frame has to make room for them above the shadow
    /// space, because a callee reads its fifth argument at `[rsp + 40]` once its own frame is
    /// subtracted - the shadow space and the return address above it.
    pub outgoing_slots: u32,
    /// The register file each value belongs to, by virtual register. A value's class comes from its C
    /// type, not from the allocation, so the lowering records it and the allocator reads it.
    pub classes: Vec<Class>,
    /// The values this function returns: the ones a `return` hands back, which have to end up in
    /// `rax` and are worth keeping there.
    pub returned: Vec<VReg>,
    /// How many arguments it takes. A caller-saved register may only be allocated when this is two
    /// or fewer: arguments arrive in `rcx`, `rdx`, `r8` and `r9`, and moving the first one into `r8`
    /// would destroy the third before anything had read it.
    pub param_count: usize,
    /// Whether anything in this function calls another. A function that calls has to keep the
    /// callee-saved registers intact for its caller and can keep its own values in them; a function
    /// that calls nothing has neither obligation, and can use caller-saved registers instead - which
    /// are destroyed by a call, and there is no call.
    pub makes_call: bool,
    /// Whether this function takes `...`: its prologue writes the register arguments into the
    /// caller's home area, because that is what a `va_list` walks - the four registers, then the stack
    /// arguments, contiguously (ADR-006).
    pub variadic: bool,
    /// Whether the body moves `rsp`: a variable-length array or an `alloca` allocates at run time,
    /// which means the frame has to be addressed from `rbp` instead. The encoder reads this flag and
    /// nothing else.
    pub dynamic_stack: bool,
    /// The locals that stayed in the frame, for the debug information: name, type and **frame offset**, which
    /// the encoder adds `body_base` to because that depends on which registers the allocator saved (`M11.4b`).
    pub locals: Vec<dwarf::LocalVariable>,
    /// The locals `mem2reg` promoted, for the debug information: name, type and the value they became. The
    /// register and the range are the allocator's answer, so they are added when the function is encoded - this
    /// is the C-level fact and the value, nothing more (`11.4c`).
    pub promoted: Vec<PromotedLocal>,
    /// **The parameters the source named.** Same shape as `promoted`, and for the same reason: a parameter is a
    /// value with a register and a range, not a slot - it only needs a different tag in the debug information
    /// (`M241`).
    pub parameters: Vec<PromotedLocal>,
    /// The blocks, in layout order.
    pub blocks: Vec<MachineBlock>,
}

/// **What the debugger should be able to print**, from the front end's own facts: a defined file-scope object
/// with a name the program can use. The compiler's own objects (`.str0`) are skipped - a debugger listing them
/// would bury the ones a person wrote - and so is anything the linker gives no address to.
///
/// The type comes from `cir`, where the C type still exists; the *encoding* is what tells a debugger to show a
/// signed number, an unsigned one, a float or an address, and it is decided here because this is where the
/// C type is still known (`M11.4a`).
fn described_globals(
    module: &crate::cir::Module,
    names: &crate::intern::Interner,
) -> Vec<dwarf::GlobalVariable> {
    module
        .globals
        .iter()
        .filter(|global| global.defined && !global.name.starts_with('.'))
        .filter_map(|global| {
            // A type of unknown size is incomplete, and an object cannot be of one: nothing to describe.
            module.types.size_of(global.ty)?;
            // **The same answer the locals get**: one place decides what `int` means to a debugger.
            let (encoding, size) = dwarf::encoding_of(&module.types, global.ty)?;
            Some(dwarf::GlobalVariable {
                name: global.name.clone(),
                type_label: module.types.describe_with(global.ty, names),
                size,
                encoding,
                offset: 0,
            })
        })
        .collect()
}

/// One local that became a value, before the allocator says where that value lives.
#[derive(Debug, Clone)]
pub struct PromotedLocal {
    pub name: String,
    pub type_label: String,
    pub size: u8,
    pub encoding: u8,
    /// The virtual register the value was lowered to, if it has one: a constant carried inside the instruction
    /// that reads it never gets a register, and a local whose value is a constant is still a local a debugger
    /// should be able to name (`M238`).
    pub values: Vec<VReg>,
}

/// Lower a whole translation unit to a COFF object, or say what is not lowered - and, when asked,
/// the listing `--explain` prints.
///
/// The listing is a **by-product of the same lowering**, not a second compile: one pass over
/// `module.funcs` produces both, so asking to be shown what the compiler made cannot make it work
/// twice, and the two cannot disagree about a function.
pub(crate) fn object(
    module: &crate::cir::Module,
    names: &crate::intern::Interner,
    explain: bool,
    files: &[crate::source::SourceFile],
    debug_info: bool,
) -> Result<(Vec<u8>, Vec<crate::back::Explained>), NotYet> {
    let (image, explained) = assemble(module, names, explain)?;
    Ok((coff::write_image(&image, files, debug_info), explained))
}

/// The same lowering, stopping at the image: a *linker* needs the sections, their symbols and their
/// relocations, and the object writer's job is to put them in a file it will not be linking.
pub(crate) fn image(
    module: &crate::cir::Module,
    names: &crate::intern::Interner,
) -> Result<coff::Image, NotYet> {
    Ok(assemble(module, names, false)?.0)
}

fn assemble(
    module: &crate::cir::Module,
    names: &crate::intern::Interner,
    explain: bool,
) -> Result<(coff::Image, Vec<crate::back::Explained>), NotYet> {
    // The debug information is decided at the *writer*; this pass always collects what it would describe.
    let functions = lower::lower(module, names)?;
    let data = data_section(module)?;
    let assembled = coff::assemble(&functions, data, &described_globals(module, names));
    // **After `assemble`, not before it**: the listing shows where each value ended up, and that is
    // the allocator's answer - which `assemble` has already paid for. Asking for it here costs no
    // second scan, which is the same rule the listing itself follows.
    let explained = if explain {
        explain_listing(module, &functions, &assembled.allocations, names)
    } else {
        Vec::new()
    };
    Ok((assembled.image, explained))
}

/// **What this back end made of each function**, for `--explain`: every machine operation, in
/// program order, with the span of the source that asked for it.
///
/// The operations here still name their `VReg`s - allocation to physical registers happens after
/// this, in `regalloc` - so this is the lowering's own view, not the encoder's. What it has that
/// Cranelift's listing does not is **a span per operation**: `MachineBlock::spans` is the same array
/// the line table is built from, which is why the numbered lines beside the operations cannot
/// disagree with a backtrace.
///
/// `functions` and `module.funcs` are the same functions in the same order, which is what lets the
/// `cir` half be read off the module rather than being carried through the lowering.
fn explain_listing(
    module: &crate::cir::Module,
    functions: &[MachineFunction],
    allocations: &[regalloc::Allocation],
    names: &crate::intern::Interner,
) -> Vec<crate::back::Explained> {
    // `functions` and `module.funcs` are the same functions in the same order, and one allocation per
    // function comes back from the same loop - so a `zip` that quietly stopped early would print a
    // truncated listing rather than fail. Asserted rather than hoped for.
    debug_assert!(
        functions.len() == module.funcs.len() && functions.len() == allocations.len(),
        "the listing must have one set of CIR instructions and one allocation per lowered function"
    );
    functions
        .iter()
        .zip(&module.funcs)
        .zip(allocations)
        .map(|((function, func), allocation)| crate::back::Explained {
            name: function.name.clone(),
            cir: crate::back::cir_listing(&module.types, func, names),
            machine: machine_listing(function, allocation),
            listing: String::new(),
        })
        .collect()
}

/// **The lowered operations, with the block boundaries that make them readable.**
///
/// Each block contributes a header, its operations, and its terminator. Without the boundaries two
/// operations in different blocks print identically, and an edge is invisible - which is how a wrong
/// value in a loop took three readings to find (`M184`): the listing showed the same register twice and
/// the reason was that two *different* values had been given it.
fn machine_listing(
    function: &MachineFunction,
    allocation: &regalloc::Allocation,
) -> Vec<(Span, String)> {
    function
        .blocks
        .iter()
        .enumerate()
        .flat_map(|(index, block)| {
            let span = block.spans.first().copied().unwrap_or_default();
            let header = (span, format!("block {index} ({} ops)", block.ops.len()));
            let ops = block
                .ops
                .iter()
                .zip(&block.spans)
                .map(|(op, span)| (*span, located(&format!("{op:?}"), allocation)));
            let terminator = (span, located(&format!("{:?}", block.term), allocation));
            std::iter::once(header)
                .chain(ops)
                .chain(std::iter::once(terminator))
        })
        .collect()
}

/// An operation's own spelling with each `VReg(n)` replaced by where the allocator put it: `%rcx`, or
/// `[spill+0x18]`.
///
/// **The text is this compiler's own `Debug` output**, so scanning for `VReg(` is safe: no other
/// place in an operation's spelling can produce those five bytes. A value nothing reads keeps its
/// `VReg(n)` - `live_location` answers `None` for it - because naming the allocator's filler entry
/// would be a register that is not there.
fn located(text: &str, allocation: &regalloc::Allocation) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("VReg(") {
        out.push_str(&rest[..at]);
        rest = &rest[at + 5..];
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        let index = rest[..digits].parse::<u32>().unwrap_or(u32::MAX);
        // Skip the closing paren when there is one, so the replacement does not keep it.
        let after = if rest[digits..].starts_with(')') {
            &rest[digits + 1..]
        } else {
            &rest[digits..]
        };
        match allocation.live_location(regalloc::VReg(index)) {
            Some(location) => out.push_str(&location.describe()),
            None => {
                out.push('v');
                out.push_str(&index.to_string());
            }
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The objects in the data section: their bytes, laid out in the order the module holds them, each
/// at its type's alignment, with the name of every one and where it starts.
///
/// A global that is only *declared* is not laid out: it is a name the linker resolves, and the object
/// says so with an undefined symbol. A global that is *defined* always has bytes - the initialiser the
/// front end wrote, or as many zeroes as its type takes, because a defined object with no initialiser
/// holds zero (C99 6.7.8p10) - so a defined object whose type has no size is a gap to report rather
/// than an object to leave out.
fn data_section(module: &crate::cir::Module) -> Result<coff::Data, NotYet> {
    let mut data = coff::Data::default();
    for global in &module.globals {
        if !global.defined {
            data.undefined.push(global.name.clone());
            continue;
        }
        let align = module
            .types
            .align_of(global.ty)
            .unwrap_or(1)
            .max(1)
            .max(global.alignas) as usize;
        data.align = data.align.max(align as u32);
        while data.bytes.len() % align != 0 {
            data.bytes.push(0);
        }
        data.symbols.push(coff::DataSymbol {
            name: global.name.clone(),
            offset: data.bytes.len() as u32,
            align: align as u32,
            size: module
                .types
                .size_of(global.ty)
                .unwrap_or(0)
                .max(global.init.as_ref().map_or(0, |init| init.len() as u64))
                as u32,
            thread: global.thread,
            external: global.external,
            // `int shared;` with no initialiser is a *tentative* definition, and one in two units is
            // still one object; `int shared = 1;` is a definition, and two of those are a duplicate.
            tentative: global.external && global.init.is_none(),
        });
        // The object's own start in the section, so the addresses inside it can be named from there.
        let start = data.bytes.len() as u32;
        for relocation in &global.relocations {
            data.relocations.push(coff::DataRelocation {
                offset: start + relocation.offset,
                symbol: relocation.symbol.clone(),
                addend: relocation.addend,
            });
        }
        match &global.init {
            Some(init) => data.bytes.extend_from_slice(init),
            None => {
                let size = module.types.size_of(global.ty).ok_or_else(|| NotYet {
                    message: format!(
                        "a defined object of incomplete type {}",
                        module.types.describe(global.ty)
                    ),
                    span: global.span,
                })? as usize;
                data.bytes.resize(data.bytes.len() + size, 0);
            }
        }
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **A multiply by a constant that does not fit `imul`'s immediate must not panic.** The encoder
    /// writes the constant into `69 /r id` when it fits, and materialises it into the destination when
    /// it does not; that second path used to fall into `binary_immediate`, which is the `81`-group path
    /// and says so with an `expect`.
    ///
    /// **No C program can reach it today**, and that is why it needs a hand-built operation rather than
    /// a source file: the lowering marks a constant carryable only when it fits, so a constant too big
    /// arrives as a value. The path exists to make the encoder total - a constant shared between a
    /// multiply and an addition would take it - so it is tested where it lives.
    #[test]
    fn a_multiply_by_a_constant_too_big_for_the_immediate_encodes() {
        let dividend = VReg(0);
        let product = VReg(1);
        let block = MachineBlock {
            ops: vec![Op::Binary {
                dst: product,
                op: BinOp::Mul,
                left: dividend,
                // 5 000 000 000 does not survive `imul`'s sign-extended `id`.
                right: Operand::Immediate(5_000_000_000),
                size: 8,
                signed: false,
            }],
            spans: vec![Span::default()],
            term: BlockTerm::Return(Some(product)),
        };
        let func = MachineFunction {
            name: "f".to_owned(),
            external: true,
            frame_bytes: 0,
            outgoing_slots: 0,
            classes: vec![Class::Integer, Class::Integer],
            returned: vec![product],
            param_count: 1,
            makes_call: false,
            variadic: false,
            dynamic_stack: false,
            locals: Vec::new(),
            promoted: Vec::new(),
            parameters: Vec::new(),
            blocks: vec![block],
        };
        let allocation = regalloc::allocate(&func);
        let encoded = encode::function(&func, &allocation);
        // `0F AF` is `imul r, r/m`, and the constant is in a register rather than the field.
        assert!(
            encoded.code.windows(2).any(|pair| pair == [0x0F, 0xAF]),
            "the register form was not emitted: {:02x?}",
            encoded.code
        );
    }

    /// The smallest function that made the register pool true: a leaf with a shift.
    fn a_leaf_with_a_shift() -> MachineFunction {
        // `v0 = v0 + 1; v0 >>= 1`, on a parameter: a shift is what makes `shifts_or_divides` true.
        let block = MachineBlock {
            ops: vec![
                Op::Binary {
                    dst: VReg(1),
                    op: BinOp::Add,
                    left: VReg(0),
                    right: Operand::Immediate(1),
                    size: 8,
                    signed: false,
                },
                Op::Shift {
                    dst: VReg(2),
                    left: VReg(1),
                    right: Operand::Immediate(1),
                    right_signed: false,
                    left_shift: false,
                    size: 8,
                    signed: false,
                },
            ],
            spans: vec![Span::default(); 2],
            term: BlockTerm::Return(Some(VReg(2))),
        };
        MachineFunction {
            name: "f".to_owned(),
            external: true,
            frame_bytes: 0,
            outgoing_slots: 0,
            classes: vec![Class::Integer; 3],
            returned: vec![VReg(2)],
            param_count: 1,
            makes_call: false,
            variadic: false,
            dynamic_stack: false,
            locals: Vec::new(),
            promoted: Vec::new(),
            parameters: Vec::new(),
            blocks: vec![block],
        }
    }

    /// **A leaf whose pool would otherwise be two registers is still offered the callee-saved ones.**
    ///
    /// A shift fixes `rcx` and `rdx`, so the scratch pair becomes `r10`/`r11` and the allocatable pool
    /// was cut to `[r8, r9]`; `spare_registers` handed out the callee-saved set only when that pool came
    /// out *empty*, which it never does. `mix` therefore had two registers for two loop-carried
    /// variables plus every temporary, and the allocator spilled the loop variables to keep the
    /// temporaries - 43 instructions against 36 (`M182`, `M183`). Offering the set costs nothing: the
    /// prologue saves exactly the callee-saved registers the allocation *uses*.
    #[test]
    fn a_leaf_with_a_shift_is_offered_the_callee_saved_registers() {
        let registers = a_leaf_with_a_shift().registers();
        assert!(
            registers.integer.contains(&Reg(3)),
            "rbx was not offered to a leaf that shifts: {:?}",
            registers.integer
        );
        // The callers-saved registers left after the scratch pair, then the callee-saved set: one
        // argument arrives in `rcx`, which is not in either list, so nothing is filtered out.
        let mut wanted = vec![Reg(8), Reg(9)];
        wanted.extend_from_slice(&regalloc::CALLEE_SAVED);
        assert_eq!(
            registers.integer, wanted,
            "the pool is `[r8, r9]` followed by the callee-saved set"
        );
    }

    /// **The order is a cost, not a preference**: `regalloc` takes the first free register, so the
    /// caller-saved ones have to come first or a function pays two `mov`s per register it never
    /// needed to use. The callee-saved registers are there for pressure, not for ordinary use.
    #[test]
    fn a_caller_saved_register_is_offered_before_a_callee_saved_one() {
        let registers = a_leaf_with_a_shift().registers();
        let first_callee = registers
            .integer
            .iter()
            .position(|register| regalloc::CALLEE_SAVED.contains(register))
            .expect("a callee-saved register is offered");
        let last_caller = registers
            .integer
            .iter()
            .rposition(|register| regalloc::CALLER_SAVED.contains(register))
            .expect("a caller-saved register is offered");
        assert!(
            last_caller < first_callee,
            "a callee-saved register is offered before a caller-saved one: {:?}",
            registers.integer
        );
    }

    /// **A comparison is encoded at the width it was given**, both sides of the boundary.
    ///
    /// `M212` found that neither integer comparison shape carried a width at all, so the encoder had to
    /// assume 64 and every 32-bit comparison came out as `REX.W` - which is a byte, and which reads as
    /// "these operands are 64-bit" when they are not (`M213`). The test pins both widths because the
    /// interesting failure is symmetric: a 32-bit `cmp` for a 64-bit comparison is wrong, not just small.
    #[test]
    fn a_comparison_is_encoded_at_the_width_it_was_given() {
        for (size, wide) in [(4u8, false), (8u8, true)] {
            let block = MachineBlock {
                ops: vec![Op::Compare {
                    dst: VReg(2),
                    op: crate::cir::CmpOp::Less,
                    left: VReg(0),
                    right: Operand::Value(VReg(1)),
                    size,
                    signed: true,
                }],
                spans: vec![Span::default()],
                term: BlockTerm::Return(Some(VReg(2))),
            };
            let func = MachineFunction {
                name: "f".to_owned(),
                external: true,
                frame_bytes: 0,
                outgoing_slots: 0,
                classes: vec![Class::Integer; 3],
                returned: vec![VReg(2)],
                param_count: 2,
                makes_call: false,
                variadic: false,
                dynamic_stack: false,
                locals: Vec::new(),
                promoted: Vec::new(),
                parameters: Vec::new(),
                blocks: vec![block],
            };
            let encoded = encode::function(&func, &regalloc::allocate(&func));
            // `39 /r` is `cmp r/m, r`: the opcode, then a modrm with both fields in registers.
            let at: Vec<usize> = (1..encoded.code.len().saturating_sub(1))
                .filter(|index| encoded.code[*index] == 0x39 && encoded.code[index + 1] >= 0xC0)
                .collect();
            assert!(!at.is_empty(), "no `cmp` was encoded for size {size}");
            for index in at {
                // A `REX` byte is `0100WRXB`: bit 3 is `W`, and `0xF8` masks everything else off.
                let prefixed = encoded.code[index - 1] & 0xF8 == 0x48;
                assert_eq!(
                    prefixed,
                    wide,
                    "size {size}: a `cmp` was encoded {} `REX.W`: {:02x?}",
                    if prefixed { "with" } else { "without" },
                    encoded.code
                );
            }
        }
    }

    /// **A 32-bit operation is encoded as a 32-bit operation**, and that is what makes the zero
    /// extension after it unnecessary: a write to a 32-bit register clears bits 32-63 by itself, so
    /// `canonicalise` has nothing left to do. It used to be the opposite - `add` with `REX.W`, then
    /// `mov %eax,%eax` to clean the upper half - six such moves in `mix`'s loop body alone (`M185`).
    ///
    /// Asserted on the bytes, because that is where the defect was: the operation said `size: 4` and
    /// the encoding said 64 bits, which no listing shows.
    #[test]
    fn a_thirty_two_bit_operation_is_encoded_in_thirty_two_bits() {
        let block = MachineBlock {
            ops: vec![Op::Binary {
                dst: VReg(1),
                op: BinOp::Add,
                left: VReg(0),
                right: Operand::Immediate(1),
                size: 4,
                signed: false,
            }],
            spans: vec![Span::default()],
            term: BlockTerm::Return(Some(VReg(1))),
        };
        let func = MachineFunction {
            name: "f".to_owned(),
            external: true,
            frame_bytes: 0,
            outgoing_slots: 0,
            classes: vec![Class::Integer, Class::Integer],
            returned: vec![VReg(1)],
            param_count: 1,
            makes_call: false,
            variadic: false,
            dynamic_stack: false,
            locals: Vec::new(),
            promoted: Vec::new(),
            parameters: Vec::new(),
            blocks: vec![block],
        };
        let encoded = encode::function(&func, &regalloc::allocate(&func));
        // `REX.W` before the `81`/`83` group, or before a register-to-register add, is the defect.
        assert!(
            !encoded
                .code
                .windows(2)
                .any(|pair| pair[0] == 0x48 && matches!(pair[1], 0x81 | 0x83 | 0x01 | 0x89)),
            "a 32-bit operation was encoded as 64-bit: {:02x?}",
            encoded.code
        );
        // And no `mov %eax,%eax`: `89 /r` with the register field equal to the r/m field and **no
        // `REX.W`** - the prefix is the whole difference between `mov %eax,%eax` (the zero extension
        // this removes) and `mov %r8,%rax` (an ordinary 64-bit move, which stays). Scanning bytes
        // without the prefix flags the second as the first, which is what the first version of this
        // assertion did.
        //
        // **The scan walks bytes, it does not decode instructions**, so an immediate byte between
        // `0x40` and `0x4F` would read as a prefix and a `0xC0`-and-up byte after an `0x89` as a
        // modrm. What makes it sound here is the function: one `add` of the constant 1, so the only
        // immediate in the encoding is `0x01`, and the destination is a register, so no displacement
        // follows. A general check would have to decode; this one asserts about a shape it is given.
        let mut rex_w = false;
        for index in 0..encoded.code.len().saturating_sub(1) {
            let byte = encoded.code[index];
            if (0x40..=0x4F).contains(&byte) {
                rex_w = byte & 0x08 != 0;
                continue;
            }
            let modrm = encoded.code[index + 1];
            if byte == 0x89 && modrm >= 0xC0 && (modrm & 7) == ((modrm >> 3) & 7) && !rex_w {
                panic!(
                    "a same-register 32-bit move survived at {index}: {:02x?}",
                    encoded.code
                );
            }
            rex_w = false;
        }
    }

    /// **The listing shows the block boundaries**, because that is what a reader needs when a value is
    /// wrong: the operations of a block, where the block starts, and which edge leaves it. One block with
    /// two operations contributes four lines - a header, the operations, and the terminator - and the
    /// terminator's registers are resolved like any other operation's.
    #[test]
    fn the_listing_names_each_block_and_its_terminator() {
        let func = a_leaf_with_a_shift();
        let allocation = regalloc::allocate(&func);
        let listing = machine_listing(&func, &allocation);
        assert_eq!(
            listing.len(),
            1 + 2 + 1,
            "header, two operations, terminator"
        );
        assert_eq!(listing[0].1, "block 0 (2 ops)");
        assert!(
            listing[3].1.starts_with("Return("),
            "the terminator is last: {:?}",
            listing[3].1
        );
        // The terminator reads the value the second operation defined, so its register is resolved.
        assert!(
            !listing[3].1.contains("VReg("),
            "a terminator's values are located too: {:?}",
            listing[3].1
        );
    }

    /// **The listing's three cases**, which is what makes it honest: a value with a register, one in
    /// a frame slot, and one the allocator never gave a place - the last keeps its `v<n>` rather than
    /// naming `locations`' filler entry, which would be a register that is not there.
    #[test]
    fn every_live_value_carries_its_range_and_every_operation_its_offset() {
        // **The arithmetic `M11.4c` will depend on, pinned before anything depends on it.** A variable's
        // location list is (operation range -> register), so two things must hold: a value with a home has a
        // range, and the encoder records one code offset per operation in the same flat order. An index that
        // agreed by accident would produce location lists that are wrong by a block.
        let func = a_leaf_with_a_shift();
        let operations: usize = func.blocks.iter().map(|block| block.ops.len()).sum();
        let allocation = regalloc::allocate(&func);
        let mut empty = 0;
        for (value, range) in allocation.ranges.iter().enumerate() {
            // One fact, one place: asking whether a value has a home and asking whether it has a range are
            // the same question now, so they cannot disagree.
            assert_eq!(
                allocation
                    .live_location(regalloc::VReg(value as u32))
                    .is_some(),
                range.is_some(),
                "value {value}: a home and a range are the same fact"
            );
            match (range.is_some(), *range) {
                (true, Some((start, end))) => {
                    // **An empty range is legal and real**: the parameter of this two-operation function has
                    // `0..0`, because it is defined where it is read and the allocator gives it a home anyway.
                    // So the *writer* has to drop those entries - an empty one tells a debugger a variable was
                    // in a register for no time at all - and it is this test's job to say they exist.
                    if start == end {
                        empty += 1;
                    }
                    assert!(
                        start <= end,
                        "value {value}'s range {start}..{end} runs backwards"
                    );
                    assert!(
                        end <= operations + func.blocks.len(),
                        "value {value}'s range {start}..{end} is outside the {operations} operations"
                    );
                }
                (true, None) => panic!("value {value} has a home and no range"),
                (false, Some(_)) => panic!("value {value} has a range and no home"),
                (false, None) => {}
            }
        }
        eprintln!(
            "regalloc: {operations} operations, {empty} value(s) with an empty range - the writer must \
             drop those"
        );
        // And the encoder's map: one offset per operation, never decreasing, because an operation that
        // emits nothing shares its address with the next (`M229`'s hazard).
        let encoded = encode::function(&func, &allocation);
        assert_eq!(
            encoded.lines.len(),
            operations,
            "one line entry per operation is what makes an operation index an address"
        );
        let offsets: Vec<u32> = encoded.lines.iter().map(|(at, _)| *at).collect();
        assert!(
            offsets.windows(2).all(|pair| pair[0] <= pair[1]),
            "code offsets must not go backwards: {offsets:?}"
        );
    }

    #[test]
    fn an_operation_is_listed_with_where_the_allocator_put_its_values() {
        let allocation = regalloc::Allocation {
            locations: vec![
                regalloc::Location::Register(regalloc::Reg::RCX),
                regalloc::Location::Spill(8),
                regalloc::Location::Register(regalloc::Reg::RAX),
            ],
            ranges: vec![Some((0, 4)), Some((1, 9)), None],
            saved: Vec::new(),
            saved_floats: Vec::new(),
            spill_bytes: 16,
        };
        assert_eq!(
            located(
                "Call { dst: Some(VReg(0)), args: [VReg(1)], tail: Some(VReg(2)) }",
                &allocation
            ),
            "Call { dst: Some(%rcx), args: [[spill+8]], tail: Some(v2) }"
        );
    }

    #[test]
    fn an_operation_knows_what_it_reads_and_writes() {
        let add = Op::Binary {
            dst: VReg(2),
            op: BinOp::Add,
            left: VReg(0),
            right: Operand::Value(VReg(1)),
            size: 4,
            signed: true,
        };
        assert_eq!(add.defined(), Some(VReg(2)));
        // **Collected here rather than by an accessor on `Op`**: the allocator walks operands now, and
        // keeping a `Vec`-returning `operands()` alive for two assertions would be an interface kept for
        // its only caller (`M198`).
        let mut read = Vec::new();
        add.each_operand(|value| read.push(value));
        assert_eq!(read, vec![VReg(0), VReg(1)]);
        let store = Op::StoreMemory {
            base: VReg(3),
            offset: 0,
            src: VReg(4),
            size: 8,
        };
        assert_eq!(store.defined(), None);
        let mut read = Vec::new();
        store.each_operand(|value| read.push(value));
        assert_eq!(read, vec![VReg(3), VReg(4)]);
    }

    /// The address-to-line table, held to the three things a map needs: every entry points inside
    /// the code, the offsets only ever go forward, and every line it names is a line of the source.
    ///
    /// It has no other reader yet - the image does not write them out - so this test is what keeps
    /// the collection honest until it does. A table nothing reads is a table that is wrong.
    #[test]
    fn every_operation_records_where_it_came_from() {
        use crate::options::Options;
        use crate::pp::preprocess;
        use crate::source::SourceFile;

        let source = "int f(int a, int b) {
  int c = a + b;
  c = c * 2;
  return c;
}
                      int main(void) { return f(3, 4); }
";
        let file = SourceFile::new("t.c", source);
        let options = Options::default();
        let mut preprocessed = preprocess(&file, &options, &());
        let parsed = crate::parse::parse(&mut preprocessed, &options.budgets);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let built = image(&parsed.module, preprocessed.names()).expect("it lowers");
        assert!(!built.lines.is_empty(), "no lines were collected at all");
        assert!(
            built.lines.len() >= 8,
            "two functions of a dozen operations produced {} lines",
            built.lines.len()
        );
        let mut previous = 0;
        for (at, span) in &built.lines {
            assert!(
                (*at as usize) < built.text.len(),
                "a line begins at {at}, past the end of {} bytes of code",
                built.text.len()
            );
            assert!(
                *at >= previous,
                "the offsets are not in order: {at} after {previous}"
            );
            previous = *at;
            assert!(
                (span.start as usize) + (span.len as usize) <= source.len(),
                "a span runs past the end of the source"
            );
            assert!(span.len > 0, "an empty span names no line");
        }
    }
}
