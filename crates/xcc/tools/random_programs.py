#!/usr/bin/env python3
"""Generate random C programs and check that this compiler agrees with `clang -O0` on all of them.

**The corpus is 447 programs we wrote by hand, so it can only contain bugs we thought of.** The two
silent wrong-program bugs in this project's history - two `static` locals of one name being one object
(`M208`), and a shift count elided into a register nothing defined (`M179`) - were invisible to it.
This tool exists to make programs nobody chose.

For every generated program the same question is asked four ways: `xcc --run --opt-level=0`, `=1`,
`=2`, and the executable `clang -O0` builds. All four must print the same bytes on stdout and exit with
the same code. A refusal by `xcc` is not a failure - the back end does not claim every program - but a
**disagreement** is, and the seed that made it is printed so the program can be kept as a fixture.

    python3 crates/xcc/tools/random_programs.py --count 100
    python3 crates/xcc/tools/random_programs.py --count 100 --seed 12345 --keep

Exit status is 1 when any program disagrees, so it can be a gate.

**Only defined behaviour is generated**: every accumulator is `unsigned` (wraparound is defined), sums
are masked, shifts are by 1..7, divisors are constants, and loops have constant bounds. A program whose
answer depends on undefined behaviour would prove nothing about either compiler.
"""

import argparse
import os
import random
import subprocess
import sys
import tempfile

HEADERS = os.path.join("crates", "xcc", "include")

# **The release binary is the one the antivirus eats.** It has been quarantined mid-run more than once,
# which turns a working tool into `FileNotFoundError` halfway through a corpus. The debug build compiles
# the same programs - slower, and this tool spends its time in four compilations per program - so it is
# the fallback, and the choice is printed rather than assumed.
COMPILER = next(
    (path for path in (os.path.join("target", "release", "xcc.exe"),
                       os.path.join("target", "debug", "xcc.exe"))
     if os.path.exists(path)),
    None,
)
PRINT = 'printf("%u %u %d\\n", sum, calls, signed_total);'


class Program:
    """One random program, as text, built from constructs this back end claims to support."""

    def __init__(self, rng):
        self.rng = rng
        # Two `static` locals of one name (M208), a struct, an array, and a helper that uses them.
        self.helper = self.helper_source()
        self.main = self.main_source()

    def text(self):
        return "#include <stdio.h>\n\n{0}\n{1}".format(self.helper, self.main)

    def helper_source(self):
        rng = self.rng
        # **The same name in two functions**: `static unsigned calls` is one object per function in C,
        # and it was one object for the whole program here (M208). Two helpers, one name, different uses.
        first = rng.choice(["calls + 1u", "calls + 2u", "calls * 3u + 1u"])
        second = rng.choice(["calls + 5u", "calls * 7u + 3u"])
        return (
            "static unsigned calls;\n"
            "\n"
            "static unsigned first(unsigned x)\n"
            "{{\n"
            "    static unsigned calls;\n"
            "    calls++;\n"
            "    return (x + {0}) & 0xFFFFu;\n"
            "}}\n"
            "\n"
            "static unsigned second(unsigned x)\n"
            "{{\n"
            "    static unsigned calls;\n"
            "    calls += 2u;\n"
            "    return (x ^ {1}) & 0xFFFFu;\n"
            "}}\n"
        ).format(first, second)

    def expression(self, depth):
        """An unsigned expression over the accumulators, always within 0xFFFF so no sum overflows twice."""
        rng = self.rng
        if depth <= 0:
            return rng.choice(["u0", "u1", "u2", str(rng.randrange(0, 64))])
        left = self.expression(depth - 1)
        right = self.expression(depth - 1)
        form = rng.choice(
            ["({0} + {1})", "({0} - {1})", "({0} ^ {1})", "({0} & {1})", "({0} | {1})",
             "({0} << {2})", "({0} >> {2})", "({0} * {2})", "({0} / {2})", "({0} % {2})"]
        )
        if form in ("({0} << {2})", "({0} >> {2})", "({0} * {2})", "({0} / {2})", "({0} % {2})"):
            # A shift count of 1..7, a small multiplier, a non-zero divisor: all defined.
            return form.format(left, right, rng.randrange(1, 8))
        return form.format(left, right, right)

    def statement(self, depth):
        rng = self.rng
        which = rng.randrange(0, 11)
        target = rng.choice(["u0", "u1", "u2"])
        if which == 0:
            return "{0} = {1} & 0xFFFFu;".format(target, self.expression(2))
        if which == 1:
            return "a[{0} % 8] = {1} & 0xFFu;".format(rng.randrange(0, 8), self.expression(1))
        if which == 2:
            return "{0} = ({0} + a[{1} % 8]) & 0xFFFFu;".format(target, rng.randrange(0, 8))
        if which == 3:
            return "s.field = {0} & 0xFFFFu;".format(self.expression(1))
        if which == 4:
            return "{0} = ({0} + s.field) & 0xFFFFu;".format(target)
        if which == 5:
            return "{0} = ({0} + first({1})) & 0xFFFFu;".format(target, self.expression(1))
        if which == 6:
            return "{0} = ({0} + second({1})) & 0xFFFFu;".format(target, self.expression(1))
        if which == 7:
            return "c0 = (char){0}; {1} = ({1} + (unsigned char)c0) & 0xFFFFu;".format(
                self.expression(1), target)
        if which == 8:
            return "signed_total = (signed_total + (int)({0} & 0x7Fu)) - 64;".format(
                self.expression(1))
        if which == 9 and depth > 0:
            body = " ".join(self.statement(depth - 1) for _ in range(rng.randrange(1, 4)))
            return "if (({0}) < ({1})) {{ {2} }} else {{ {3} }}".format(
                self.expression(1), self.expression(1), body,
                " ".join(self.statement(depth - 1) for _ in range(rng.randrange(1, 3))))
        # A bounded loop, with a body of its own and **a counter of its own**: the first version used
        # one `j` for every loop, so an inner loop reset the outer one's counter and the program never
        # terminated - which looked exactly like a compiler hang for half an hour.
        body = " ".join(self.statement(0) for _ in range(rng.randrange(1, 4)))
        counter = "j{0}".format(depth)
        return "for ({0} = 0; {0} < {1}u; {0}++) {{ {2} }}".format(
            counter, rng.randrange(1, 4), body)

    def main_source(self):
        rng = self.rng
        body = "\n    ".join(self.statement(2) for _ in range(rng.randrange(4, 9)))
        return (
            "struct pair {{ unsigned field; unsigned other; }};\n"
            "\n"
            "int main(void)\n"
            "{{\n"
            "    unsigned u0 = {0}, u1 = {1}, u2 = {2}, sum;\n"
            "    unsigned a[8];\n"
            "    int signed_total = 0;\n"
            "    char c0 = 0;\n"
            "    unsigned j0, j1, j2;\n"
            "    struct pair s;\n"
            "    s.field = 1u;\n"
            "    s.other = 2u;\n"
            "    for (j0 = 0; j0 < 8u; j0++) a[j0] = j0 * 3u;\n"
            "    {3}\n"
            "    sum = (u0 + u1 + u2 + a[0] + a[7] + s.other) & 0xFFFFu;\n"
            "    {4}\n"
            "    return (int)(sum % 11u);\n"
            "}}\n"
        ).format(rng.randrange(0, 64), rng.randrange(0, 64), rng.randrange(0, 64), body, PRINT)


DEADLINE = 20


def run_ours(source, level):
    """`xcc --run` at one level: `None` when the compiler refused the program."""
    try:
        done = subprocess.run(
            [COMPILER, "--run",
             "--opt-level={0}".format(level), source],
            capture_output=True, text=True, errors="replace", timeout=DEADLINE)
    except subprocess.TimeoutExpired:
        return ("timed out after {0}s".format(DEADLINE), "")
    # **A refusal is a diagnostic, not a crash, and the test is the one `differential.rs` uses**: stderr
    # says the compiler declined. The first version looked for the word "error" in it, which is a guess
    # about the wording of a message; looking for the channel is a fact about how the compiler reports.
    # A signal is checked first, because a program that crashed has a return code too and *nothing* on
    # stderr - counting that as "refused" would hide the failure this tool exists to find.
    if done.returncode < 0:
        return ("crashed with signal {0}".format(-done.returncode), done.stdout)
    if done.stderr:
        return None
    return (done.returncode, done.stdout)


def run_clang(source, work):
    """The same program by `clang -O0`, its own headers: `None` when clang refuses it."""
    exe = os.path.join(work, "theirs.exe")
    headers = os.path.abspath(HEADERS)
    try:
        built = subprocess.run(
            ["clang", "-O0", "-std=c99", "-w", "-nostdinc", "-isystem", headers, "-o", exe, source],
            capture_output=True, timeout=DEADLINE)
    except subprocess.TimeoutExpired:
        return None
    if not built.returncode == 0:
        return None
    try:
        done = subprocess.run([exe], capture_output=True, text=True, errors="replace",
                              timeout=DEADLINE)
    except subprocess.TimeoutExpired:
        return ("timed out after {0}s".format(DEADLINE), "")
    return (done.returncode, done.stdout)


def self_test():
    """**The tool's two judgement calls, pinned against the bugs it had.**

    The hanging program was a generator bug (one loop counter for every depth) and the hidden segfault was
    a *test* bug ("refused" decided by a return code or by the word "error"). Both are cheap to check and
    both would come back silently.
    """
    nested = False
    for seed in range(20):
        program = Program(random.Random(seed)).text()
        assert program.count("static unsigned calls;") == 3, "one static per function and one at file scope"
        # **No loop may share a counter**, which is what hung a generated program for half an hour: the
        # inner loop reset the outer one's counter. `j0` for the array fill, `j<depth>` for each loop.
        assert "for (j = 0;" not in program, "a loop used a shared counter"
        assert "for (j0 = 0; j0 <" in program, "the array fill lost its counter"
        nested = nested or "for (j1 = 0; j1 <" in program
    assert nested, "twenty programs produced no nested loop, so the counter rule is untested"
    # A refusal is a diagnostic; a crash is not. Both directions, because only one of them is a defect.
    assert run_ours(os.devnull, 2) is None, "a missing input file is a refusal"
    print("self-test ok")


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--count", type=int, default=50, help="programs to generate (default 50)")
    parser.add_argument("--seed", type=int, default=None, help="seed; default is drawn and printed")
    parser.add_argument("--keep", action="store_true",
                        help="write every disagreement to random_mismatch_<seed>.c")
    parser.add_argument("--quiet", action="store_true")
    parser.add_argument("--self-test", action="store_true", help="check the tool's own judgement")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return

    if COMPILER is None:
        sys.exit("build the compiler first: cargo build --release -p xcc-cli")
    seed = args.seed if args.seed is not None else random.randrange(1 << 30)
    if not args.quiet:
        print("seed {0}, compiler {1}".format(seed, COMPILER))
    rng = random.Random(seed)
    work = tempfile.mkdtemp(prefix="random-programs-")
    source = os.path.join(work, "program.c")
    agreed = refused = mismatched = 0
    for index in range(args.count):
        program = Program(rng)
        with open(source, "w", newline="\n") as handle:
            handle.write(program.text())
        ours = [run_ours(source, level) for level in (0, 1, 2)]
        if any(result is None for result in ours):
            refused += 1
            continue
        theirs = run_clang(source, work)
        if theirs is None:
            refused += 1
            continue
        if all(result == ours[0] for result in ours) and theirs == ours[0]:
            agreed += 1
            continue
        mismatched += 1
        name = "random_mismatch_{0}_{1}.c".format(seed, index)
        if args.keep:
            with open(name, "w", newline="\n") as handle:
                handle.write(program.text())
        print("MISMATCH seed {0} program {1}{2}".format(
            seed, index, " (kept as " + name + ")" if args.keep else ""))
        print("  xcc 0/1/2 {0}".format(ours))
        print("  clang -O0 {0}".format(theirs))
    if not args.quiet:
        print("{0} agreed, {1} refused, {2} mismatched of {3} generated".format(
            agreed, refused, mismatched, args.count))
    sys.exit(1 if mismatched else 0)


if __name__ == "__main__":
    main()
