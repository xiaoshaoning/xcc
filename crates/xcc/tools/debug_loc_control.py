#!/usr/bin/env python3
"""**A constructed control for `.debug_loc`**: the smallest COFF object this project can write by hand.

Four discriminators have been eliminated against the location lists this compiler emits - the form of
`DW_AT_location`, relocations, the DIE's offset, the register numbering - and every element of the object is
verified correct while `llvm-dwarfdump` still reports an address range that exists in no section of the file. At
that point there is nothing left to learn from re-reading our bytes: what is needed is an object whose *only*
content is one compile unit, one subprogram and one list, so that "the reader rejects this" and "the reader rejects
what we write" become different answers.

    python3 crates/xcc/tools/debug_loc_control.py             # DWARF 4, .debug_loc
    python3 crates/xcc/tools/debug_loc_control.py --loclists  # DWARF 5, .debug_loclists
    python3 crates/xcc/tools/debug_loc_control.py --keep      # leave the object on disk

`--loclists` asks the second half of the question: if this machine's readers do not implement DWARF 4's
`.debug_loc` in COFF, do they implement DWARF 5's `.debug_loclists`? The answer decides whether register-resident
locals are worth emitting at all here - and the two modes are one flag apart, which is the point of a control.

Exit status is 0 when the reader accepts the control, 1 when it refuses it - which is the answer, not a failure.
"""

import struct
import subprocess
import sys
import tempfile
import os

MACHINE_AMD64 = 0x8664
DEBUG_FLAGS = 0x4200_0040  # initialized data, read, discardable

DW_TAG_COMPILE_UNIT = 0x11
DW_TAG_SUBPROGRAM = 0x2E
DW_TAG_VARIABLE = 0x34
AT_NAME, AT_LOW_PC, AT_HIGH_PC, AT_LOCATION = 0x03, 0x11, 0x12, 0x02
AT_LOCLISTS_BASE = 0x8C
DW_UT_COMPILE = 0x01
DW_LLE_START_END = 0x07
DW_LLE_END_OF_LIST = 0x00
FORM_STRING, FORM_ADDR, FORM_DATA8, FORM_SEC_OFFSET = 0x08, 0x01, 0x07, 0x17
DW_OP_REG0 = 0x50


def uleb(value):
    out = bytearray()
    while value >= 0x80:
        out.append((value & 0x7F) | 0x80)
        value >>= 7
    out.append(value)
    return bytes(out)


def abbreviation(code, tag, children, attributes):
    """One declaration, whose attribute list ends with a **pair** of zero bytes (DWARF 4, 7.3)."""
    out = uleb(code) + uleb(tag) + bytes([1 if children else 0])
    for attribute, form in attributes:
        out += uleb(attribute) + uleb(form)
    return out + b"\x00\x00"


def die(code, *values):
    return uleb(code) + b"".join(values)


def text(value):
    return value.encode() + b"\x00"


def debug_sections():
    """The three sections, with one function at `[0, 6)` and one local in `rax` over that range.

    **No line table, on purpose**: the control asks one question, and a `DW_AT_stmt_list` would add a second
    section that answers nothing. A first version had a parameter for it whose only job was to assert that the
    caller left it alone - a knob nobody could turn, which is a knob that should not exist.
    """
    abbrev = (
        abbreviation(1, DW_TAG_COMPILE_UNIT, True, [(AT_NAME, FORM_STRING), (AT_LOW_PC, FORM_ADDR),
                                                    (AT_HIGH_PC, FORM_DATA8)])
        + abbreviation(2, DW_TAG_SUBPROGRAM, True, [(AT_NAME, FORM_STRING), (AT_LOW_PC, FORM_ADDR),
                                                    (AT_HIGH_PC, FORM_DATA8)])
        + abbreviation(3, DW_TAG_VARIABLE, False, [(AT_NAME, FORM_STRING), (AT_LOCATION, FORM_SEC_OFFSET)])
        + b"\x00"  # end of the abbreviation table
    )
    while len(abbrev) % 4:
        abbrev += b"\x00"

    body = (
        die(1, text("t.c"), struct.pack("<Q", 0), struct.pack("<Q", 6))
        + die(2, text("f"), struct.pack("<Q", 0), struct.pack("<Q", 6))
        # **The list's offset inside the section**, not an index into an offset table and not an offset from
        # `DW_AT_loclists_base`: the reader that refused this at kind `1c` - our own length field - was reading at
        # zero, which says it wants the absolute offset here.
        + die(3, text("x"), struct.pack("<I", 0))
        + b"\x00"  # end of the function's children
        + b"\x00"  # end of the unit's children
    )
    info = struct.pack("<I", len(body) + 7) + struct.pack("<H", 4) + struct.pack("<I", 0) + bytes([8]) + body

    loc = (
        struct.pack("<Q", 0)
        + struct.pack("<Q", 6)
        + bytes([2])
        + bytes([DW_OP_REG0])
        + struct.pack("<Q", 0)
        + struct.pack("<Q", 0)
    )
    return [(b".debug_abbrev", abbrev), (b".debug_info", info), (b".debug_loc", loc)]


def loclists_sections():
    """The same control in DWARF 5: version 5, `.debug_loclists`, and `DW_AT_loclists_base`.

    The shape DWARF 5 asks for: a header (length, version, address size, segment size, offset-entry count), then
    one entry per list - here `DW_LLE_start_end` with the same `[0, 6)` and the same register - terminated by
    `DW_LLE_end_of_list`. The unit names the section's start with `DW_AT_loclists_base`, and a variable's
    `DW_AT_location` is an offset from it.
    """
    abbrev = (
        abbreviation(1, DW_TAG_COMPILE_UNIT, True, [(AT_NAME, FORM_STRING), (AT_LOW_PC, FORM_ADDR),
                                                    (AT_HIGH_PC, FORM_DATA8), (AT_LOCLISTS_BASE, FORM_SEC_OFFSET)])
        + abbreviation(2, DW_TAG_SUBPROGRAM, True, [(AT_NAME, FORM_STRING), (AT_LOW_PC, FORM_ADDR),
                                                    (AT_HIGH_PC, FORM_DATA8)])
        + abbreviation(3, DW_TAG_VARIABLE, False, [(AT_NAME, FORM_STRING), (AT_LOCATION, FORM_SEC_OFFSET)])
        + b"\x00"
    )
    while len(abbrev) % 4:
        abbrev += b"\x00"

    # The list, at offset 12 in `.debug_loclists` (after the header, with no offset table).
    # **One byte**: `DW_OP_reg0` has no operand, so a length of two swallows the terminator.
    expression = bytes([1, DW_OP_REG0])
    entry = bytes([DW_LLE_START_END]) + struct.pack("<Q", 0) + struct.pack("<Q", 6) + expression
    list_bytes = entry + bytes([DW_LLE_END_OF_LIST])
    header = struct.pack("<H", 5) + bytes([8, 0]) + struct.pack("<I", 0)
    loclists = struct.pack("<I", len(header) + len(list_bytes)) + header + list_bytes
    base = 12  # the first list's offset: four bytes of length and eight of header

    body = (
        die(1, text("t.c"), struct.pack("<Q", 0), struct.pack("<Q", 6), struct.pack("<I", base))
        + die(2, text("f"), struct.pack("<Q", 0), struct.pack("<Q", 6))
        + die(3, text("x"), struct.pack("<I", base))
        + b"\x00" + b"\x00"
    )
    # **A version-5 unit header is not a version-4 one**: the unit *type* comes before the address size, which is
    # why the first version of this was rejected with "the unit type encoding is not valid".
    header = struct.pack("<H", 5) + bytes([DW_UT_COMPILE, 8]) + struct.pack("<I", 0)
    info = struct.pack("<I", len(body) + len(header)) + header + body
    return [(b".debug_abbrev", abbrev), (b".debug_info", info), (b".debug_loclists", loclists)]


def coff(sections):
    """A COFF object with no symbols and no relocations: sections, then a string table for the long names."""
    strings = bytearray(b"\x00\x00\x00\x00")
    long_names = []
    for name, _ in sections:
        if len(name) > 8:
            long_names.append(len(strings))
            strings += name + b"\x00"
        else:
            long_names.append(None)
    strings[0:4] = struct.pack("<I", len(strings))

    header_size = 20 + 40 * len(sections)
    at = header_size
    placed = []
    for _, data in sections:
        placed.append(at)
        at += len(data)
        while at % 4:
            at += 1
    string_table_at = at
    total = string_table_at + len(strings)

    out = bytearray(total)
    header = struct.pack("<HHIIIHH", MACHINE_AMD64, len(sections), 0, string_table_at, 0, 0, 0)
    out[0:20] = header
    for index, ((name, data), offset) in enumerate(zip(sections, placed)):
        header_at = 20 + 40 * index
        field = bytearray(8)
        if long_names[index] is None:
            field[: len(name)] = name
        else:
            spelled = b"/%d" % long_names[index]
            field[: len(spelled)] = spelled
        out[header_at : header_at + 8] = field
        struct.pack_into("<I", out, header_at + 8, 0)  # virtual size
        struct.pack_into("<I", out, header_at + 12, 0)  # virtual address
        struct.pack_into("<I", out, header_at + 16, len(data))  # size of raw data
        struct.pack_into("<I", out, header_at + 20, offset)
        struct.pack_into("<I", out, header_at + 24, 0)  # no relocations
        struct.pack_into("<I", out, header_at + 28, 0)  # no line numbers
        struct.pack_into("<H", out, header_at + 32, 0)
        struct.pack_into("<H", out, header_at + 34, 0)
        struct.pack_into("<I", out, header_at + 36, DEBUG_FLAGS)
        out[offset : offset + len(data)] = data
    out[string_table_at:] = strings
    return bytes(out)


def main():
    keep = "--keep" in sys.argv
    loclists = "--loclists" in sys.argv
    path = os.path.join(tempfile.gettempdir(), "debug_loc_control.obj")
    with open(path, "wb") as handle:
        handle.write(coff(loclists_sections() if loclists else debug_sections()))
    try:
        checked = subprocess.run(["llvm-dwarfdump", "--verify", path], capture_output=True, text=True)
        listing = subprocess.run(
        ["llvm-dwarfdump", "--debug-loclists" if loclists else "--debug-loc", path],
        capture_output=True,
        text=True,
    )
    except FileNotFoundError:
        sys.exit("llvm-dwarfdump is not on PATH, and this control has nothing to say without a reader")
    print(checked.stdout.strip())
    print(listing.stdout.strip())
    # **A classifier, and a fragile one**: it matches the reader's own wording. If llvm-dwarfdump renames the
    # sentence this tool reports REFUSED for a file it accepts, which is the safe direction to be wrong in.
    accepted = "No errors" in checked.stdout
    print(("ACCEPTED" if accepted else "REFUSED") + ": " + path)
    if not keep and accepted:
        os.remove(path)
    sys.exit(0 if accepted else 1)


if __name__ == "__main__":
    main()
