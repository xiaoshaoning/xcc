#!/usr/bin/env python3
"""Classify every instruction this compiler emits, against clang -O0, over the corpus.

**A census, not a benchmark**: it counts instruction *classes* on the same programs both compilers
accept, so a claim like "our copies are 28x clang's" is a measurement with a denominator rather than an
impression from one function. Deterministic - an instruction count is a property of the code, so a change
to it can be argued about; a duration cannot (`M168`).

Needs `objdump` and `clang` on PATH (msys64). Run from the repository root:

    python3 crates/xcc/tools/codegen_census.py

The classes are rough on purpose - a disassembly is not a dataflow - but they are the *same* rough classes
for both compilers, which is what makes the ratios mean something. `M209` is the run that found the copies
at 28x clang's, 15.6% of everything this compiler emits.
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
FRAME = re.compile(r"\(%r(sp|bp)\)")
RMEM = re.compile(r"\(%r[a-z0-9]+(,%r[a-z0-9]+,?[0-9]?)?\)")
ARITH = {
    "add", "sub", "and", "or", "xor", "cmp", "imul", "mul", "idiv", "div", "neg", "not", "test",
    "shl", "shr", "sar", "inc", "dec", "sete", "setne", "sets", "setg", "setl", "cbw", "cdq", "cqo",
}


def instructions(path):
    out = subprocess.run([OBJDUMP, "-d", path], capture_output=True, text=True, errors="replace").stdout
    found = []
    for line in out.splitlines():
        m = INS.match(line)
        if m:
            found.append((m.group(1), m.group(2)))
    return found


def classify(ins):
    c = collections.Counter()
    for mn, arg in ins:
        c["total"] += 1
        if mn in ("ret", "leave", "push", "pop") or (mn in ("sub", "add") and arg.endswith("%rsp")):
            c["frame"] += 1
        elif mn.startswith("movs") or mn.startswith("movz"):
            c["extend"] += 1
        elif FRAME.search(arg):
            # **Any instruction that touches the frame**, not only a `mov`: `cmp (%rsp),%rax` and
            # `add (%rbp),%rax` are frame traffic as much as a load is, and counting only the moves
            # made this class understate both compilers by however much arithmetic reads memory
            # (`M210`).
            c["frame access"] += 1
        elif mn == "lea":
            c["lea"] += 1
        elif mn.startswith("mov"):
            ops = arg.split(",")
            if len(ops) == 2 and ops[0].startswith("%") and ops[1].startswith("%"):
                c["copy" + (" (self)" if ops[0] == ops[1] else "")] += 1
            elif len(ops) == 2 and RMEM.search(ops[0]):
                c["mem read"] += 1
            elif len(ops) == 2 and RMEM.search(ops[1]):
                c["mem write"] += 1
            else:
                c["mov imm/other"] += 1
        elif mn.startswith("j") or mn == "call":
            c["control"] += 1
        elif mn in ARITH:
            c["arith"] += 1
        else:
            c["other"] += 1
    return c


def self_test():
    """**The classifier, checked against instructions whose class is not a matter of opinion.**

    A regex over a disassembly is a measurement like any other, and the numbers it produces went into
    `AUDIT.md`. If a later change to the patterns quietly moved an instruction between classes, the census
    would say so with a different table and nobody would know which of the two was wrong.
    """
    cases = [
        (("push", "%rbx"), "frame"),
        (("sub", "$0x40,%rsp"), "frame"),
        (("ret", ""), "frame"),
        (("movslq", "%ebx,%rbx"), "extend"),
        (("movzx", "%al,%eax"), "extend"),
        (("mov", "%rbx,%rsi"), "copy"),
        (("mov", "%rbx,%rbx"), "copy (self)"),
        (("mov", "0x20(%rsp),%rax"), "frame access"),
        (("cmp", "(%rbp),%rax"), "frame access"),
        (("mov", "(%rax),%rdx"), "mem read"),
        (("mov", "%rdx,(%rax)"), "mem write"),
        (("mov", "$0x1,%eax"), "mov imm/other"),
        (("lea", "0x4(%rax),%rbx"), "lea"),
        (("imul", "$0x4,%rax,%rbx"), "arith"),
        (("cmp", "%rax,%rbx"), "arith"),
        (("jne", "0x20 <f+0x20>"), "control"),
        (("call", "0x100 <printf>"), "control"),
    ]
    for ins, expected in cases:
        got = classify([ins])
        got.pop("total", None)
        winner = max(got, key=got.get) if got else "nothing"
        assert winner == expected, "{}: expected {}, got {}".format(ins, expected, winner)
    print("classifier: {} cases ok".format(len(cases)))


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
    keys = ["total", "frame", "frame access", "extend", "lea", "copy", "copy (self)", "mem read",
            "mem write", "mov imm/other", "arith", "control", "other"]
    subprocess.run(["cmd", "/c", "rmdir", "/s", "/q", work], capture_output=True) if os.name == "nt" else None
    print("{} programs (both compilers accepted them)".format(programs))
    print("{:16} {:>7} {:>7}   {:>7} {:>7}   {:>10}".format("class", "xcc", "share", "clang", "share", "ratio"))
    for key in keys:
        a, b = totals["xcc " + key], totals["clang " + key]
        ta, tb = totals["xcc total"], totals["clang total"]
        ratio = "{:.2f}x".format(a / b) if b else "-"
        print("{:16} {:7} {:6.1f}%   {:7} {:6.1f}%   {:>10}".format(
            key, a, 100 * a / ta, b, 100 * b / tb, ratio))


if __name__ == "__main__":
    if "--self-test" in sys.argv:
        self_test()
    else:
        main()
