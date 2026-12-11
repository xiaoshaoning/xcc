#!/usr/bin/env python3
"""Find which CodeView record `link.exe` calls corrupt, without rebuilding the compiler.

The problem this exists for (`M11.5` phase A2): `llvm-pdbutil` reads every record this compiler writes and prints
the same shapes `cl.exe` writes, while `link.exe` answers `LNK4209: debug information corrupt` and drops the
module's symbols. Three hypotheses died to experiments that each cost a compiler rebuild and a revert; this makes
each one cost a second.

Two operations on a COFF object, and each produces a file the linker can be pointed at:

    --drop-kind <hex>      drop every symbol record of that kind
    --drop-record <n>      drop the n-th symbol record, counting from zero

Both **rebase** the `End` field of every surviving `S_GPROC32`: that field is a byte offset *within* the symbols
subsection, so removing bytes ahead of it moves it, and a record left pointing at the wrong place would make the
tool manufacture the corruption it is trying to find.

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

    def bytes_of(self, name):
        section = self.section(name)
        return bytes(self.data[section["ptr"] : section["ptr"] + section["size"]])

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
            if value and value >= removed_at + removed_len:
                struct.pack_into("<I", body, field, value - removed_len)
        shifted[index] = [kind, bytes(body)]
    return shifted


def link_verdict(path, workdir):
    """What `link.exe` says about this object: True when it carries no `LNK4209`."""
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
    return "LNK4209" not in text, text.strip()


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
    compiler = os.environ.get("XCC", "target/debug/xcc.exe")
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
        ok, text = link_verdict(same, workdir)
        assert ok, f"a no-op rewrite stopped linking cleanly: {read_error(text)}"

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

        ok, _ = link_verdict(ours, workdir)
    print(
        "self-test: round trip identical, no-op rewrite links clean, a drop removes exactly one record;"
        f" xcc's object today is {'clean' if ok else 'still CORRUPT'} (reported, not asserted)"
    )


def count_of(path):
    data = Object(open(path, "rb").read()).bytes_of(".debug$S")
    for kind, body in parse_codeview(data):
        if kind == DEBUG_S_SYMBOLS:
            return len(parse_symbols(body))
    return 0


def splice(path, drop=None, drop_kind=None, keep=None):
    """Our `.debug$S` with some symbol records removed, ready to write."""
    obj = Object(open(path, "rb").read())
    subsections = parse_codeview(obj.bytes_of(".debug$S"))
    out = []
    for kind, body in subsections:
        if kind != DEBUG_S_SYMBOLS:
            out.append([kind, body])
            continue
        records = parse_symbols(body)
        positions = symbol_positions(records)
        if drop_kind is not None:
            removed_at, removed_len, keep_records = _slice_by_kind(records, positions, drop_kind)
        elif drop is not None:
            at = positions[drop]
            length = 2 + len(records[drop][1])
            length += -(positions[drop] + length) % 4
            removed_at, removed_len = at, length
            keep_records = [r for i, r in enumerate(records) if i != drop]
        else:
            removed_at, removed_len, keep_records = 0, 0, records
        if keep is not None:
            keep_records = keep_records[:keep]
        if removed_len:
            keep_records = rebase(keep_records, removed_at, removed_len)
        out.append([kind, encode_symbols(keep_records)])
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
    if "--symbols-from" in sys.argv:
        other = sys.argv[sys.argv.index("--symbols-from") + 1]
        swap = splice_with(path, other)
        out = os.path.join(workdir, "swap.obj")
        open(out, "wb").write(Object(open(path, "rb").read()).with_section(".debug$S", swap))
        ok, text = link_verdict(out, workdir)
        print(f"{'clean ' if ok else 'CORRUPT'} | symbols of {os.path.basename(other)} inside {os.path.basename(path)}")
        if not ok and "LNK4209" not in text:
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
        ok, text = link_verdict(out, workdir)
        print(f"{'clean ' if ok else 'CORRUPT'} | {label}")
        if not ok and "LNK4209" not in text:
            print(f"          {read_error(text)}")


if __name__ == "__main__":
    main()
