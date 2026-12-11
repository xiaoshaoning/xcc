#!/usr/bin/env python3
"""Find which CodeView record `link.exe` calls corrupt, without rebuilding the compiler.

The problem this exists for (`M11.5` phase A2): `llvm-pdbutil` reads every record this compiler writes and prints
the same shapes `cl.exe` writes, while `link.exe` answers `LNK4209: debug information corrupt` and drops the
module's symbols. Three hypotheses died to experiments that each cost a compiler rebuild and a revert; this makes
each one cost a second.

Operations on a COFF object, each producing a file the linker can be pointed at. **Every one of them reports a
verdict** - `clean`, `corrupt` (`LNK4209`) or `failed` - because a link that never ran returns no `LNK4209` either:

    <obj>                              drop each symbol record in turn, one variant per record
    --drop-kind <hex>                  drop every record of that kind     (invalid: see below)
    --drop-record <n>                  drop the n-th record in the object (invalid: see below)
    --symbols-from <obj>               use another object's symbols subsection
    --substitute-kind <hex> --sample <obj>
                                       replace every record of that kind with the sample's
    --promote-to-id                    rewrite S_GPROC32 as the S_GPROC32_ID cl.exe writes, with a type stream

**The two drop modes are kept for what they proved, not for what they measure**: dropping any single record makes
`link.exe` answer `LNK4209` even in `cl.exe`'s own object, because a `S_DEFRANGE` binds to the `S_LOCAL` before it.
A removal experiment measures the removal. Substitution is the mode that isolates a record.

The drop modes **rebase** the `End` field of every surviving `S_GPROC32`: that field is a byte offset *within* the
symbols subsection, so removing bytes ahead of it moves it, and a record left pointing at the wrong place would make
the tool manufacture the corruption it is trying to find.

The rewrite never rebuilds the file: new section bytes are appended and the section header is pointed at them, which
leaves every other offset in the object untouched. `--self-test` proves both halves of that claim - a parse and
re-encode of a real object's `.debug$S` is byte-identical, and a rewrite that changes nothing still links clean.
"""

import os
import struct
import subprocess
import sys
import tempfile

CV_SIGNATURE_C13 = 4
DEBUG_S_SYMBOLS = 0xF1

KINDS = {
    0x1101: "S_OBJNAME",
    0x113C: "S_COMPILE3",
    0x1110: "S_GPROC32",
    0x1147: "S_GPROC32_ID",
    0x1012: "S_FRAMEPROC",
    0x1111: "S_REGREL32",
    0x110B: "S_BPREL32",
    0x113E: "S_LOCAL",
    0x1141: "S_DEFRANGE_REGISTER",
    0x114F: "S_PROC_ID_END",
}

MSVC = (
    "C:/Program Files (x86)/Microsoft Visual Studio/2022/BuildTools/VC/Tools/MSVC/"
    "14.44.35207/bin/Hostx64/x64"
)


def kind_name(kind):
    return KINDS.get(kind, f"0x{kind:04X}")


class Object:
    """A COFF object, kept as bytes plus the offsets that describe its parts."""

    def __init__(self, data):
        self.data = bytearray(data)
        (self.nsec,) = struct.unpack_from("<H", self.data, 2)
        (self.symtab,) = struct.unpack_from("<I", self.data, 8)
        (self.nsyms,) = struct.unpack_from("<I", self.data, 12)
        (self.opt,) = struct.unpack_from("<H", self.data, 16)
        self.sections = []
        at = 20 + self.opt
        for i in range(self.nsec):
            name = bytes(self.data[at + 40 * i : at + 40 * i + 8]).rstrip(b"\0").decode("latin1")
            size, ptr = struct.unpack_from("<II", self.data, at + 40 * i + 16)
            self.sections.append({"name": name, "size": size, "at": at + 40 * i, "ptr": ptr})

    def section(self, name):
        for section in self.sections:
            if section["name"] == name:
                return section
        raise SystemExit(f"no section named {name}")

    def has(self, name):
        """Whether the object has this section - **a question, so it has an answer**: `section()` raises, and using
        that exception to steer the program made "does it have one?" look like an error path (`M251` review)."""
        return any(section["name"] == name for section in self.sections)

    def bytes_of(self, name):
        section = self.section(name)
        return bytes(self.data[section["ptr"] : section["ptr"] + section["size"]])

    def with_new_section(self, name, content):
        """A copy of this object with a section **it does not have yet**.

        The section table sits directly after the file header, so adding a header shifts every byte after it - and
        every pointer in the file has to move with them. That is the whole cost of adding `.debug$T` to an object
        written by a compiler that emits no types (`M251`).
        """
        out = bytearray(self.data[:20])
        struct.pack_into("<H", out, 2, self.nsec + 1)
        old_table = 20 + self.opt
        # **The optional header sits between the file header and the section table** and is copied, not skipped:
        # an object without one is the common case, and a tool that only works for the common case says so in an
        # assertion rather than by quietly dropping bytes (`M251` review).
        out.extend(self.data[20:old_table])
        out.extend(self.data[old_table : old_table + 40 * self.nsec])
        shift = 40
        for i in range(self.nsec):
            at = 20 + 40 * i
            for field in (20, 24, 28):  # raw data, relocations, line numbers
                (value,) = struct.unpack_from("<I", out, at + field)
                if value:
                    struct.pack_into("<I", out, at + field, value + shift)
        header = bytearray(40)
        header[0 : len(name)] = name.encode("latin1")
        body = self.data[old_table + 40 * self.nsec :]
        struct.pack_into("<II", header, 16, len(content), len(out) + 40 + len(body))
        # **The characteristics are copied from the reference objects**, not invented: `cl.exe` writes
        # `0x42100040` for both `.debug$S` and `.debug$T` - initialised data, discardable, readable - and a section
        # with zero flags is what made a hand-built type stream unlinkable (`M251`).
        struct.pack_into("<I", header, 36, 0x42100040)
        out.extend(header)
        out.extend(body)
        while len(out) % 4 != 0:
            out.append(0)
        out.extend(content)
        symbol_table = struct.unpack_from("<I", out, 8)[0]
        if symbol_table:
            struct.pack_into("<I", out, 8, symbol_table + shift)
        return bytes(out)

    def with_section(self, name, content):
        """A copy of this object whose named section holds `content`.

        **The content is appended, not spliced in**: the section header is pointed at bytes at the end of the file,
        which leaves the symbol table, the string table and every other section exactly where they were. The old
        bytes stay behind as dead space, which no reader follows.
        """
        section = self.section(name)
        out = bytearray(self.data)
        while len(out) % 4 != 0:
            out.append(0)
        pointer = len(out)
        out.extend(content)
        struct.pack_into("<II", out, section["at"] + 16, len(content), pointer)
        return bytes(out)


def parse_codeview(data):
    """`.debug$S`: a signature, then `{ kind, length, body }` with each body padded to four bytes."""
    (signature,) = struct.unpack_from("<I", data, 0)
    if signature != CV_SIGNATURE_C13:
        raise SystemExit(f"not a CodeView section: signature {signature}")
    subsections = []
    at = 4
    while at + 8 <= len(data):
        kind, length = struct.unpack_from("<II", data, at)
        subsections.append([kind, bytes(data[at + 8 : at + 8 + length])])
        at += 8 + length + (-length % 4)
    return subsections


def encode_codeview(subsections):
    out = bytearray(struct.pack("<I", CV_SIGNATURE_C13))
    for kind, body in subsections:
        out.extend(struct.pack("<II", kind, len(body)))
        out.extend(body)
        out.extend(b"\0" * (-len(body) % 4))
    return bytes(out)


def parse_symbols(body):
    """A symbols subsection: `{ length, kind, payload }` records, each padded to four bytes."""
    records = []
    at = 0
    while at + 4 <= len(body):
        length, kind = struct.unpack_from("<HH", body, at)
        if length == 0:
            break
        records.append([kind, bytes(body[at + 4 : at + 2 + length])])
        at += 2 + length + (-(2 + length) % 4)
    return records


def encode_symbols(records):
    out = bytearray()
    for kind, payload in records:
        out.extend(struct.pack("<HH", len(payload) + 2, kind))
        out.extend(payload)
        out.extend(b"\0" * (-(2 + len(payload) + 2) % 4))
    return bytes(out)


def symbol_positions(records):
    """Where each record starts, as the `End` field of a `S_GPROC32` counts: bytes from the subsection's start."""
    positions = []
    at = 0
    for kind, payload in records:
        positions.append(at)
        at += 2 + len(payload) + 2
        at += -at % 4
    return positions


def rebase(records, removed_at, removed_len):
    """Move every `End` that pointed past the removed bytes, so no record is left pointing into the gap."""
    shifted = list(records)
    for index, (kind, payload) in enumerate(shifted):
        if kind not in (0x1110, 0x1147) or len(payload) < 12:
            continue
        parent, end, nxt = struct.unpack_from("<III", payload, 0)
        body = bytearray(payload)
        for field, value in ((4, end), (0, parent), (8, nxt)):
            if not value:
                continue
            if removed_at < value < removed_at + removed_len:
                # **A record whose target was removed is not a variant, it is a bug in the removal**: its `End`
                # would point at whichever record slid into the gap, and the linker would answer about that
                # instead of about the record under test.
                raise SystemExit(
                    f"a surviving record's End ({value}) points inside the removed bytes "
                    f"[{removed_at}, {removed_at + removed_len})"
                )
            if value >= removed_at + removed_len:
                struct.pack_into("<I", body, field, value - removed_len)
        shifted[index] = [kind, bytes(body)]
    return shifted


def link_verdict(path, workdir):
    """What `link.exe` says about this object: `clean`, `corrupt` (`LNK4209`) or `failed` (no output at all).

    **Three answers and not two**: a link that never ran - a malformed object, a missing file - returns no
    `LNK4209` either, and reporting that as `clean` would turn every broken variant into a false acquittal.
    """
    out = os.path.join(workdir, "spliced.dll")
    pdb = os.path.join(workdir, "spliced.pdb")
    result = subprocess.run(
        [
            os.path.join(MSVC, "link.exe"),
            "-nologo",
            "-DEBUG",
            "-DLL",
            "-NOENTRY",
            "-NODEFAULTLIB",
            path,
            f"-OUT:{out}",
            f"-PDB:{pdb}",
        ],
        capture_output=True,
        text=True,
        errors="replace",
    )
    text = result.stdout + result.stderr
    # **`LNK4209` first**: it is a *warning*, and `link.exe` still exits non-zero when it has emitted one, so a
    # return-code-first rule reported every corrupt variant as "failed" and the tool's own answers became noise.
    if "LNK4209" in text:
        return "corrupt", text.strip()
    if result.returncode != 0:
        return "failed", text.strip()
    return "clean", text.strip()


def read_error(text):
    """The first line that says what the linker objected to, for when it is not LNK4209."""
    for line in text.splitlines():
        if line.strip():
            return line.strip()
    return "(no output)"


def build_fixtures(workdir):
    """A clean object and ours, both from the same four-line program."""
    source = os.path.join(workdir, "splice.c")
    with open(source, "w") as f:
        f.write("int f(int x)\n{\n    return x + 1;\n}\nint main(void)\n{\n    return f(2);\n}\n")
    clean = os.path.join(workdir, "clean.obj")
    ours = os.path.join(workdir, "ours.obj")
    env = dict(os.environ)
    include = (
        "C:/Program Files (x86)/Microsoft Visual Studio/2022/BuildTools/VC/Tools/MSVC/14.44.35207/include;"
        "C:/Program Files (x86)/Windows Kits/10/Include/10.0.26100.0/ucrt;"
        "C:/Program Files (x86)/Windows Kits/10/Include/10.0.26100.0/um;"
        "C:/Program Files (x86)/Windows Kits/10/Include/10.0.26100.0/shared"
    )
    env["INCLUDE"] = include
    subprocess.run(
        [os.path.join(MSVC, "cl.exe"), "-nologo", "-Z7", "-c", source, f"-Fo:{clean}"],
        cwd=workdir,
        env=env,
        capture_output=True,
        check=True,
    )
    # **Resolved from this file, not from the caller's directory**: a relative default is an invitation to a
    # mysterious "no such file" from whatever cwd the tool happened to be run in.
    compiler = os.environ.get("XCC") or os.path.join(
        os.path.dirname(os.path.abspath(__file__)), "..", "..", "..", "target", "debug", "xcc.exe"
    )
    subprocess.run([compiler, "-g", "-c", "-o", ours, source], check=True, capture_output=True)
    return clean, ours


def self_test():
    """Two claims, both of which the tool's answers depend on."""
    with tempfile.TemporaryDirectory() as workdir:
        clean, ours = build_fixtures(workdir)
        for path in (clean, ours):
            data = Object(open(path, "rb").read()).bytes_of(".debug$S")
            # **A parse and re-encode is byte-identical**, or the tool reads the format differently from the writer
            # and every splice would be measuring the parse rather than the record.
            assert encode_codeview(parse_codeview(data)) == data, f"round trip differs for {path}"

        # **A rewrite that changes nothing still links clean**: the append-and-repoint trick is invisible to the
        # linker, which is the property that lets a splice be the only variable in an experiment.
        obj = Object(open(clean, "rb").read())
        same = os.path.join(workdir, "same.obj")
        open(same, "wb").write(obj.with_section(".debug$S", obj.bytes_of(".debug$S")))
        verdict, text = link_verdict(same, workdir)
        assert verdict == "clean", f"a no-op rewrite did not link cleanly ({verdict}): {read_error(text)}"

        # **Dropping a record removes exactly that record's bytes** - if it removed more, every bisect answer would
        # be about the removal rather than the record.
        data = Object(open(clean, "rb").read()).bytes_of(".debug$S")
        subsections = parse_codeview(data)
        body = next(b for k, b in subsections if k == DEBUG_S_SYMBOLS)
        records = parse_symbols(body)
        shorter = splice(clean, drop=0)
        after = next(b for k, b in parse_codeview(shorter) if k == DEBUG_S_SYMBOLS)
        first = 2 + len(records[0][1])
        first += -first % 4
        assert len(after) == len(body) - first, "a drop removed a different number of bytes than the record has"
        assert parse_symbols(after) == records[1:], "the records after the dropped one are not the ones that were there"

        # **The verdict can fail**: without this, `link_verdict` could return `clean` for everything and the
        # self-test would still pass, which is the shape this project keeps finding.
        broken = os.path.join(workdir, "broken.obj")
        open(broken, "wb").write(open(clean, "rb").read()[:64])
        verdict, _ = link_verdict(broken, workdir)
        assert verdict == "failed", f"an object that cannot link answered {verdict}"

        verdict, _ = link_verdict(ours, workdir)
    print(
        "self-test: round trip identical, no-op rewrite links clean, a drop removes exactly one record;"
        f" xcc's object today is {verdict} (reported, not asserted)"
    )


def count_of(path):
    """Every symbol record in the object, **across all of its symbols subsections**.

    A compiler may emit several: `cl.exe` writes one for the module and its functions, then one after each line
    subsection. The tool's unit is a record in the object, so an index has to span them - a first version counted
    only the first subsection and then indexed into the third.
    """
    obj = Object(open(path, "rb").read())
    total = 0
    for kind, body in parse_codeview(obj.bytes_of(".debug$S")):
        if kind == DEBUG_S_SYMBOLS:
            total += len(parse_symbols(body))
    return total


def splice(path, drop=None, drop_kind=None):
    """Our `.debug$S` with some symbol records removed, ready to write."""
    obj = Object(open(path, "rb").read())
    subsections = parse_codeview(obj.bytes_of(".debug$S"))
    out = []
    seen = 0
    for kind, body in subsections:
        if kind != DEBUG_S_SYMBOLS:
            out.append([kind, body])
            continue
        records = parse_symbols(body)
        positions = symbol_positions(records)
        removed_at, removed_len, keep_records = 0, 0, records
        if drop_kind is not None:
            removed_at, removed_len, keep_records = _slice_by_kind(records, positions, drop_kind)
        elif drop is not None and seen <= drop < seen + len(records):
            here = drop - seen
            length = 2 + len(records[here][1])
            length += -(positions[here] + length) % 4
            removed_at, removed_len = positions[here], length
            keep_records = [r for i, r in enumerate(records) if i != here]
        seen += len(records)
        if removed_len:
            keep_records = rebase(keep_records, removed_at, removed_len)
        out.append([kind, encode_symbols(keep_records)])
    return encode_codeview(out)


# CodeView type records, which live in `.debug$T` and are numbered from 0x1000 in the order they appear.
LF_ARGLIST = 0x1201
LF_PROCEDURE = 0x1008
T_INT4 = 0x0074


def type_stream():
    """The smallest type stream a function record can point at: an empty argument list and a procedure.

    **Numbered, not named**: a type is addressed by `0x1000 + its position`, so the argument list must come first -
    it is what the procedure refers to - and a reader that meets a forward reference before its target is entitled
    to call the stream corrupt.
    """
    out = bytearray(struct.pack("<I", CV_SIGNATURE_C13))
    arglist = struct.pack("<I", 0)  # no arguments described
    out.extend(struct.pack("<HH", len(arglist) + 2, LF_ARGLIST))
    out.extend(arglist)
    out.extend(b"\0" * (-len(out) % 4))
    procedure = struct.pack("<IBBHI", T_INT4, 0, 0, 0, 0x1000)
    out.extend(struct.pack("<HH", len(procedure) + 2, LF_PROCEDURE))
    out.extend(procedure)
    out.extend(b"\0" * (-len(out) % 4))
    return bytes(out)


def promote_to_id(codeview_bytes, type_index=0x1001):
    """`S_GPROC32` records rewritten as `S_GPROC32_ID`, carrying a type index instead of zero."""
    out = []
    for kind, body in parse_codeview(codeview_bytes):
        if kind != DEBUG_S_SYMBOLS:
            out.append([kind, body])
            continue
        records = []
        for record_kind, payload in parse_symbols(body):
            if record_kind == 0x1110 and len(payload) >= 28:
                body_of = bytearray(payload)
                struct.pack_into("<I", body_of, 24, type_index)
                records.append([0x1147, bytes(body_of)])
            else:
                records.append([record_kind, payload])
        out.append([kind, encode_symbols(records)])
    return encode_codeview(out)


def substitute_kind(target, source, kind):
    """Every record of `kind` in `target` replaced by the corresponding one from `source`.

    **Substitution and not deletion**: removing a record makes the linker answer `LNK4209` even in `cl.exe`'s own
    object, because a `S_DEFRANGE` binds to the `S_LOCAL` before it and a removed record leaves its neighbours
    dangling. A removal experiment therefore measures the removal, not the record (`M249`).
    """
    into = parse_codeview(Object(open(target, "rb").read()).bytes_of(".debug$S"))
    theirs = parse_codeview(Object(open(source, "rb").read()).bytes_of(".debug$S"))
    pool = []
    for kind_of, body in theirs:
        if kind_of == DEBUG_S_SYMBOLS:
            pool.extend(record for record in parse_symbols(body) if record[0] == kind)
    if not pool:
        raise SystemExit(f"{source} has no record of kind {kind_name(kind)}")
    out = []
    taken = 0
    for kind_of, body in into:
        if kind_of != DEBUG_S_SYMBOLS:
            out.append([kind_of, body])
            continue
        records = []
        for record_kind, payload in parse_symbols(body):
            if record_kind == kind and taken < len(pool):
                records.append(pool[taken])
                taken += 1
            else:
                records.append([record_kind, payload])
        out.append([kind_of, encode_symbols(records)])
    return encode_codeview(out)


def splice_with(target, source):
    """`target`'s `.debug$S` with `source`'s symbols subsection in place of its own."""
    into = parse_codeview(Object(open(target, "rb").read()).bytes_of(".debug$S"))
    theirs = parse_codeview(Object(open(source, "rb").read()).bytes_of(".debug$S"))
    body = next((b for k, b in theirs if k == DEBUG_S_SYMBOLS), None)
    if body is None:
        raise SystemExit(f"{source} has no symbols subsection to take")
    out = [[kind, body if kind == DEBUG_S_SYMBOLS else data] for kind, data in into]
    return encode_codeview(out)


def _slice_by_kind(records, positions, kind):
    """Remove every record of one kind as a single contiguous slice, and say how long it was."""
    hit = [i for i, (k, _) in enumerate(records) if k == kind]
    if not hit:
        raise SystemExit(f"no record of kind {kind_name(kind)}")
    first, last = hit[0], hit[-1]
    if hit != list(range(first, last + 1)):
        raise SystemExit(f"records of {kind_name(kind)} are not contiguous")
    start = positions[first]
    end = positions[last] + 2 + len(records[last][1])
    end += -(positions[last] + (2 + len(records[last][1]))) % 4
    kept = [r for i, r in enumerate(records) if not (first <= i <= last)]
    return start, end - start, kept


def main():
    if "--self-test" in sys.argv:
        self_test()
        return
    if len(sys.argv) < 2:
        raise SystemExit(__doc__)
    path = sys.argv[1]
    workdir = tempfile.mkdtemp()
    # **The direction that separates "our records are wrong" from "our object is wrong"**: put one object's symbols
    # into the other's and link. A clean answer means the records transplant and the fault is elsewhere in the file.
    if "--promote-to-id" in sys.argv:
        obj = Object(open(path, "rb").read())
        code = promote_to_id(obj.bytes_of(".debug$S"))
        rewritten = obj.with_section(".debug$S", code)
        named = Object(rewritten)
        done = (
            rewritten
            if named.has(".debug$T")
            else named.with_new_section(".debug$T", type_stream())
        )
        out = os.path.join(workdir, "typed.obj")
        open(out, "wb").write(done)
        verdict, text = link_verdict(out, workdir)
        print(f"{verdict:7} | S_GPROC32_ID with a type stream")
        if verdict == "failed":
            print(f"          {read_error(text)}")
        return
    if "--substitute-kind" in sys.argv:
        kind = int(sys.argv[sys.argv.index("--substitute-kind") + 1], 16)
        sample = sys.argv[sys.argv.index("--sample") + 1]
        content = substitute_kind(path, sample, kind)
        out = os.path.join(workdir, "subst.obj")
        open(out, "wb").write(Object(open(path, "rb").read()).with_section(".debug$S", content))
        verdict, text = link_verdict(out, workdir)
        print(f"{verdict:7} | {kind_name(kind)} taken from {os.path.basename(sample)}")
        if verdict == "failed":
            print(f"          {read_error(text)}")
        return
    if "--symbols-from" in sys.argv:
        other = sys.argv[sys.argv.index("--symbols-from") + 1]
        swap = splice_with(path, other)
        out = os.path.join(workdir, "swap.obj")
        open(out, "wb").write(Object(open(path, "rb").read()).with_section(".debug$S", swap))
        verdict, text = link_verdict(out, workdir)
        print(f"{verdict:7} | symbols of {os.path.basename(other)} inside {os.path.basename(path)}")
        if verdict == "failed":
            print(f"          {read_error(text)}")
        return
    variants = []
    if "--drop-kind" in sys.argv:
        kinds = [int(v, 16) for v in sys.argv[sys.argv.index("--drop-kind") + 1 :: 2]]
        for kind in kinds:
            variants.append((f"drop {kind_name(kind)}", splice(path, drop_kind=kind)))
    else:
        for index in range(count_of(path)):
            variants.append((f"drop record {index}", splice(path, drop=index)))
    for label, content in variants:
        out = os.path.join(workdir, "variant.obj")
        open(out, "wb").write(Object(open(path, "rb").read()).with_section(".debug$S", content))
        verdict, text = link_verdict(out, workdir)
        print(f"{verdict:7} | {label}")
        if verdict == "failed":
            print(f"          {read_error(text)}")


if __name__ == "__main__":
    main()
