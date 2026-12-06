#!/usr/bin/env python3
"""Classify every instruction this compiler emits, against clang -O0, over the corpus.

**A census, not a benchmark**: it counts instruction *classes* on the same programs both compilers
accept, so a claim like "our copies are 28x clang's" is a measurement with a denominator rather than an
impression from one function. Deterministic - an instruction count is a property of the code, so a change
to it can be argued about; a duration cannot (`M168`).

Needs `objdump` and `clang` on PATH (msys64). Run from the repository root:

    python3 crates/xcc/tools/codegen_census.py

**Two axes, not one list.** The first version classified each instruction into exactly one bucket, in order,
and that made the buckets *incomparable between compilers*: this compiler keeps values in registers, so its
arithmetic appears under `arith`, while `clang -O0` keeps them in the frame, so `addl $1,-0x4(%rbp)` was caught
by the `frame access` clause before the `arith` clause ever saw it. The same instruction shape landed in
different buckets depending on which compiler's convention produced it, and the table said `arith` was 3.5x
clang's when it was 1.50x (`M215`).

So an instruction has a **kind** (what it does: `mov`, `arith`, `extend`, ...) and a **home** (where its memory
operand is, if it has one: `none`, `frame`, `other`). The axes are orthogonal, so no ordering can steal a
count, and a compiler that changes its value-home convention moves instructions between *homes* rather than
between kinds.
"""

import collections
import glob
import os
import re
import subprocess
import sys

OBJDUMP = "objdump"
CLANG = "clang"
INS = re.compile(r"\s+[0-9a-f]+:\s+(?:[0-9a-f]{2} )+\s*(\S+)\s*(.*)")
# The parenthesised part of an operand, whatever it holds: `(%rbp)`, `(%rsp,%rax,8)`.
MEMORY = re.compile(r"\(([^)]*)\)")
RMEM = re.compile(r"\(%r[a-z0-9]+(,%r[a-z0-9]+,?[0-9]?)?\)")
ARITH = {
    "add", "sub", "and", "or", "xor", "cmp", "imul", "mul", "idiv", "div", "neg", "not", "test",
    "shl", "shr", "sar", "inc", "dec", "sete", "setne", "sets", "setg", "setl", "cbw", "cdq", "cqo",
}


# **The integer mnemonics, listed rather than derived.** Stripping a trailing `qlwb` to find the base - the
# first version of this measurement did that in a throwaway script - turns `addsd` and `subsd` into `add` and
# `sub`, so 54 floating-point additions were counted as integer arithmetic in a table that then disagreed with
# the same table computed a second way (`M216` review). A list cannot make that mistake.
INTEGER_ADD_SUB = {"add", "addb", "addw", "addl", "addq", "sub", "subb", "subw", "subl", "subq"}

ARITH_FORMS = ["register", "immediate +1", "immediate -1", "immediate small", "immediate wide",
               "immediate, frame", "memory destination", "memory source"]


def arith_form(mn, arg):
    """Classify an integer `add`/`sub` by operand form, or `None` for anything else.

    "immediate small" means a displacement that is not `+1`/`-1` and fits a signed byte - the form an
    addressing mode can absorb, which is the number `M216` put at 692 against clang's 58.
    """
    if mn not in INTEGER_ADD_SUB:
        return None
    ops = [operand.strip() for operand in arg.split(",")]
    if "(" in arg:
        return "memory destination" if "(" in ops[-1] else "memory source"
    if not ops[0].startswith("$"):
        return "register"
    if ops[-1] in ("%rsp", "%rbp"):
        return "immediate, frame"
    try:
        value = int(ops[0][1:], 16)
    except ValueError:
        return None
    if value >= 1 << 63:
        value -= 1 << 64
    if value == 1:
        return "immediate +1"
    if value == -1:
        return "immediate -1"
    return "immediate small" if abs(value) < 0x100 else "immediate wide"


def instructions(path):
    out = subprocess.run([OBJDUMP, "-d", path], capture_output=True, text=True, errors="replace").stdout
    found = []
    for line in out.splitlines():
        m = INS.match(line)
        if m:
            found.append((m.group(1), m.group(2)))
    return found


def kind(mn, arg):
    """**What the instruction does**, independently of where its operands are."""
    if mn in ("ret", "leave", "push", "pop") or (mn in ("sub", "add") and arg.endswith("%rsp")):
        return "frame"
    if mn.startswith("movs") or mn.startswith("movz"):
        return "extend"
    if mn == "lea":
        return "lea"
    if mn.startswith("mov"):
        return "mov"
    if mn.startswith("j") or mn == "call":
        return "control"
    if mn in ARITH:
        return "arith"
    return "other"


def home(arg):
    """**Where the memory is**, if anywhere: `none`, `frame` (`rsp`/`rbp`-relative) or `other`.

    A register name alone is not memory - `sub $0x40,%rsp` is an immediate and a register - so only an
    operand in parentheses counts. This is the axis that makes the two compilers comparable: they store
    values in different places, and a table that mixes "where" into "what" measures the difference in
    convention rather than the difference in work (`M215`).
    """
    # **Not `arg.split(",")`**: a memory operand has commas of its own (`0x10(%rbp,%rax,4)`), so splitting
    # first tears the base register away from its parenthesis and every indexed access reads as `other`
    # memory. The parentheses are the structure; scan for them.
    memory = MEMORY.search(arg)
    if memory is None:
        return "none"
    base = memory.group(1).split(",")[0]
    return "frame" if base in ("%rsp", "%rbp") else "other"


def copy_kind(arg):
    """The refinement of a `mov` with no memory operand: a copy, a self-copy, or an immediate.

    A segment-relative operand (`%fs:0x28`, the stack-protector read) has no parentheses, so `home` calls it
    `none` - but it is a load, not a copy, and counting it as one would inflate the column this census exists
    to measure.
    """
    ops = arg.split(",")
    if "%fs:" in arg or "%gs:" in arg:
        return "load"
    if len(ops) == 2 and ops[0].startswith("%") and ops[1].startswith("%"):
        return "copy (self)" if ops[0] == ops[1] else "copy"
    return "immediate"


def classify(ins):
    c = collections.Counter()
    for mn, arg in ins:
        c["total"] += 1
        k, h = kind(mn, arg), home(arg)
        c["kind " + k] += 1
        c["{} in {}".format(k, h)] += 1
        if k == "mov" and h == "none":
            c["mov " + copy_kind(arg)] += 1
    return c


def self_test():
    """**The classifier, checked against instructions whose class is not a matter of opinion.**

    A regex over a disassembly is a measurement like any other, and the numbers it produces went into
    `AUDIT.md`. If a later change to the patterns quietly moved an instruction between classes, the census
    would say so with a different table and nobody would know which of the two was wrong.
    """
    # kind and home are asserted separately, because the point of the rewrite is that neither can steal a
    # count from the other. The cases that used to be *ambiguous* under the old ordered list are the ones
    # worth pinning: `add (%rbp),%rax` is arithmetic **and** frame-homed, and has to say both (`M215`).
    cases = [
        (("push", "%rbx"), "frame", "none"),
        (("sub", "$0x40,%rsp"), "frame", "none"),
        (("ret", ""), "frame", "none"),
        (("movslq", "%ebx,%rbx"), "extend", "none"),
        (("movzx", "%al,%eax"), "extend", "none"),
        (("mov", "%rbx,%rsi"), "mov", "none"),
        (("mov", "0x20(%rsp),%rax"), "mov", "frame"),
        (("cmp", "(%rbp),%rax"), "arith", "frame"),
        (("add", "(%rbp),%rax"), "arith", "frame"),
        (("mov", "(%rax),%rdx"), "mov", "other"),
        (("mov", "%rdx,(%rax)"), "mov", "other"),
        (("mov", "$0x1,%eax"), "mov", "none"),
        (("lea", "0x4(%rax),%rbx"), "lea", "other"),
        (("mov", "0x10(%rbp,%rax,4),%rbx"), "mov", "frame"),
        (("mov", "%fs:0x28,%rax"), "mov", "none"),
        (("mov", "0x8(%rsp,%rcx,8),%rdx"), "mov", "frame"),
        (("imul", "$0x4,%rax,%rbx"), "arith", "none"),
        (("cmp", "%rax,%rbx"), "arith", "none"),
        (("jne", "0x20 <f+0x20>"), "control", "none"),
        (("call", "0x100 <printf>"), "control", "none"),
    ]
    for ins, want_kind, want_home in cases:
        got_kind, got_home = kind(*ins), home(ins[1])
        assert (got_kind, got_home) == (want_kind, want_home), "{}: expected {}/{}, got {}/{}".format(
            ins, want_kind, want_home, got_kind, got_home)
    # The copy refinement only applies to a `mov` with no memory operand; both halves of that rule.
    assert copy_kind("%rbx,%rsi") == "copy"
    assert copy_kind("%rbx,%rbx") == "copy (self)"
    assert copy_kind("$0x1,%eax") == "immediate"
    assert copy_kind("%fs:0x28,%rax") == "load"
    # The forms that made three throwaway scripts disagree: the suffix, and the memory operand.
    assert arith_form("addq", "$0x1,%rax") == "immediate +1"
    assert arith_form("addl", "$0x8,%rax") == "immediate small"
    assert arith_form("subq", "$0x40,%rsp") == "immediate, frame"
    assert arith_form("addl", "$0x1,-0x4(%rbp)") == "memory destination"
    assert arith_form("addq", "%rbx,%rax") == "register"
    assert arith_form("addsd", "%xmm1,%xmm0") is None
    assert arith_form("subsd", "%xmm1,%xmm0") is None
    print("classifier: {} kind/home cases ok".format(len(cases)))


def arith_census():
    """The `add`/`sub` forms, over the same corpus - the table behind `M216`'s 692 against clang's 58.

    Separate from `main` because it answers a different question (operand *form*, not instruction *kind*), and
    because a reader re-deriving the milestone's number needs the exact classifier that produced it, not a
    description of it.
    """
    me = os.path.join("target", "release", "xcc.exe")
    if not os.path.exists(me):
        sys.exit("build the compiler first: cargo build --release -p xcc-cli")
    totals = collections.Counter()
    programs = 0
    work = os.path.join(os.environ.get("TEMP", "/tmp"), "census-arith-{}".format(os.getpid()))
    os.makedirs(work, exist_ok=True)
    for path in sorted(glob.glob("tests/corpus/*.c")):
        ours = os.path.join(work, "ours.obj")
        theirs = os.path.join(work, "theirs.obj")
        if subprocess.run([me, "--opt-level", "2", "-c", "-o", ours, path], capture_output=True).returncode:
            continue
        if subprocess.run([CLANG, "-O0", "-w", "-c", "-o", theirs, path], capture_output=True).returncode:
            continue
        programs += 1
        for who, obj in (("xcc", ours), ("clang", theirs)):
            for mn, arg in instructions(obj):
                form = arith_form(mn, arg)
                if form:
                    totals[who + " " + form] += 1
    subprocess.run(["cmd", "/c", "rmdir", "/s", "/q", work], capture_output=True) if os.name == "nt" else None
    print("{} programs (both compilers accepted them)".format(programs))
    print("{:22} {:>7} {:>7}   {:>10}".format("add/sub form", "xcc", "clang", "ratio"))
    for form in ARITH_FORMS:
        a, b = totals["xcc " + form], totals["clang " + form]
        ratio = "{:.2f}x".format(a / b) if b else "-"
        print("{:22} {:7} {:7}   {:>10}".format(form, a, b, ratio))


def main():
    me = os.path.join("target", "release", "xcc.exe")
    if not os.path.exists(me):
        sys.exit("build the compiler first: cargo build --release -p xcc-cli")
    totals = collections.Counter()
    programs = 0
    work = os.path.join(os.environ.get("TEMP", "/tmp"), "census-{}".format(os.getpid()))
    os.makedirs(work, exist_ok=True)
    for path in sorted(glob.glob("tests/corpus/*.c")):
        ours = os.path.join(work, "ours.obj")
        theirs = os.path.join(work, "theirs.obj")
        if subprocess.run([me, "--opt-level", "2", "-c", "-o", ours, path], capture_output=True).returncode:
            continue
        if subprocess.run([CLANG, "-O0", "-w", "-c", "-o", theirs, path], capture_output=True).returncode:
            continue
        programs += 1
        for who, obj in (("xcc", ours), ("clang", theirs)):
            for name, count in classify(instructions(obj)).items():
                totals[who + " " + name] += count
    subprocess.run(["cmd", "/c", "rmdir", "/s", "/q", work], capture_output=True) if os.name == "nt" else None
    print("{} programs (both compilers accepted them)".format(programs))
    print("{:18} {:>7} {:>7}   {:>7} {:>7}   {:>10}".format("kind", "xcc", "share", "clang", "share", "ratio"))
    for k in ("total", "frame", "extend", "mov", "lea", "arith", "control", "other"):
        # `total` is counted once per instruction and every kind is a `kind ` key, so the totals row is the
        # one name that is not prefixed - writing it as `kind total` reads zero and the row prints as much.
        name = "total" if k == "total" else "kind " + k
        a, b = totals["xcc " + name], totals["clang " + name]
        ta, tb = totals["xcc total"], totals["clang total"]
        ratio = "{:.2f}x".format(a / b) if b else "-"
        print("{:18} {:7} {:6.1f}%   {:7} {:6.1f}%   {:>10}".format(
            "all" if k == "total" else k, a, 100 * a / ta, b, 100 * b / tb, ratio))
    print()
    print("{:18} {:>7} {:>7}   {:>7} {:>7}   {:>10}".format("kind, by home", "xcc", "share", "clang", "share", "ratio"))
    for k in ("mov", "arith"):
        for h in ("none", "frame", "other"):
            name = "{} in {}".format(k, h)
            a, b = totals["xcc " + name], totals["clang " + name]
            ta, tb = totals["xcc total"], totals["clang total"]
            ratio = "{:.2f}x".format(a / b) if b else "-"
            print("{:18} {:7} {:6.1f}%   {:7} {:6.1f}%   {:>10}".format(
                name, a, 100 * a / ta, b, 100 * b / tb, ratio))
    print()
    for k in ("copy", "copy (self)", "immediate", "load"):
        a, b = totals["xcc mov " + k], totals["clang mov " + k]
        ratio = "{:.1f}x".format(a / b) if b else "-"
        print("{:18} xcc {:5}  clang {:5}   {:>10}".format("mov " + k, a, b, ratio))


if __name__ == "__main__":
    if "--self-test" in sys.argv:
        self_test()
    elif "--arith" in sys.argv:
        arith_census()
    else:
        main()
