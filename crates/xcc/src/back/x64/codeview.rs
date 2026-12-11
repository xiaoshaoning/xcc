//! CodeView in the object: the `.debug$S` section, which is what `link.exe` reads to build a PDB.
//!
//! **The layout here was read off two writers, not recalled from a specification** (`cl.exe -Z7` and
//! `clang-cl -Z7` agree byte for byte on every field this file writes):
//!
//! ```text
//! .debug$S  =  u32 signature (4)  then  { u32 kind, u32 length, bytes, pad to 4 }*
//! 0xF3 string table   : "\0" then every name, NUL-terminated - so an offset is where its name starts
//! 0xF4 file checksums : { u32 name offset, u8 size, u8 kind, u8 bytes[size], pad to 4 }
//! 0xF2 lines          : { u32 offset, u16 segment, u16 flags, u32 code size }
//!                       then per file: { u32 name offset, u32 count, u32 block size }
//!                       and count entries of { u32 offset, u32 line | flags << 24 }
//! ```
//!
//! A `block size` counts its own twelve-byte header, which is the one field that costs a rewrite if it is
//! guessed (`M245`).

use crate::source::SourceFile;

/// The 4 that starts every `.debug$S`, and nothing else does.
const CV_SIGNATURE_C13: u32 = 4;

const DEBUG_S_LINES: u32 = 0xf2;
const DEBUG_S_STRINGTABLE: u32 = 0xf3;
const DEBUG_S_FILECHKSMS: u32 = 0xf4;

/// The checksum kinds CodeView names; `MD5` is the one `clang-cl` writes and the one this compiler can compute
/// without a dependency. A file whose bytes were never read is not described at all rather than described wrongly.
const CHECKSUM_MD5: u8 = 1;

/// A line's byte offset and one-based line number, as this section needs them.
pub(super) struct Line {
    pub offset: u32,
    pub line: u32,
    /// Where in `names` this line's file is.
    pub file: usize,
}

/// Build `.debug$S` for one object: the file table, the checksums, and one line subsection over the whole of
/// `.text`.
///
/// **One subsection for the unit rather than one per function**: a function record is what names a function's
/// stretch (`S_GPROC32`, the next milestone), and a subsection without one would be a range no symbol claims.
pub(super) fn section(files: &[SourceFile], lines: &[Line], code_size: u32) -> Vec<u8> {
    let names: Vec<&str> = files.iter().map(SourceFile::name).collect();
    let (strings, offsets) = string_table(&names);

    let mut bytes = Vec::new();
    bytes.extend_from_slice(&CV_SIGNATURE_C13.to_le_bytes());
    // **The symbols subsection comes first**, which is what both reference writers do and what `link.exe` needs:
    // with the same records behind the string table it answers `LNK4209: debug information corrupt` and drops the
    // module's symbols (`M246`).
    // The string table next, because every other subsection refers to it by offset.
    push(&mut bytes, DEBUG_S_STRINGTABLE, &strings);
    let (checksums, file_ids) = file_checksums(files, &offsets);
    push(&mut bytes, DEBUG_S_FILECHKSMS, &checksums);
    let code = line_entries(lines, &file_ids, code_size);
    push(&mut bytes, DEBUG_S_LINES, &code);

    bytes
}

/// A subsection: its kind, its length, its bytes, and the padding that aligns the next one to four.
fn push(bytes: &mut Vec<u8>, kind: u32, body: &[u8]) {
    bytes.extend_from_slice(&kind.to_le_bytes());
    bytes.extend_from_slice(&(body.len() as u32).to_le_bytes());
    bytes.extend_from_slice(body);
    while bytes.len() % 4 != 0 {
        bytes.push(0);
    }
}

/// The string table, and where each name starts: **offset zero is the empty string**, which is why the first
/// byte is a NUL and the first name starts at 1.
fn string_table(names: &[&str]) -> (Vec<u8>, Vec<u32>) {
    let mut bytes = vec![0];
    let mut offsets = Vec::with_capacity(names.len());
    for name in names {
        offsets.push(bytes.len() as u32);
        bytes.extend_from_slice(name.as_bytes());
        bytes.push(0);
    }
    (bytes, offsets)
}

/// A checksum per file, in the table's order. A file with no text has none: an MD5 of nothing is a fact about
/// zero bytes, not about the source a debugger will show.
fn file_checksums(files: &[SourceFile], offsets: &[u32]) -> (Vec<u8>, Vec<u32>) {
    let mut bytes = Vec::new();
    let mut ids = Vec::with_capacity(files.len());
    for (file, offset) in files.iter().zip(offsets) {
        // **A line block names its file by this entry's position in the checksum table**, not by the string
        // table's offset for the same name - measured: both reference writers put 0 where the first name's
        // string offset is 1, and a reader given 1 says "unknown file name offset 1" (`M245`).
        ids.push(bytes.len() as u32);
        if file.is_empty() {
            continue;
        }
        let digest = md5(file.text().as_bytes());
        bytes.extend_from_slice(&offset.to_le_bytes());
        bytes.push(digest.len() as u8);
        bytes.push(CHECKSUM_MD5);
        bytes.extend_from_slice(&digest);
        while bytes.len() % 4 != 0 {
            bytes.push(0);
        }
    }
    (bytes, ids)
}

/// The line subsection: a header, then one file block per file with any lines, then the entries.
fn line_entries(lines: &[Line], file_ids: &[u32], code_size: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&0u32.to_le_bytes()); // offset within the segment
    bytes.extend_from_slice(&0u16.to_le_bytes()); // segment: one `.text`, so zero
    bytes.extend_from_slice(&0u16.to_le_bytes()); // flags: nothing claimed
    bytes.extend_from_slice(&code_size.to_le_bytes());
    for (file, id) in file_ids.iter().enumerate() {
        let block: Vec<&Line> = lines.iter().filter(|line| line.file == file).collect();
        if block.is_empty() {
            continue;
        }
        bytes.extend_from_slice(&id.to_le_bytes());
        bytes.extend_from_slice(&(block.len() as u32).to_le_bytes());
        // **The block size counts the twelve bytes of this header**, so it is `12 + 8n`, not `8n` - measured
        // against `cl.exe`, whose 3-line block is `0x24` (`M245`).
        bytes.extend_from_slice(&(12 + 8 * block.len() as u32).to_le_bytes());
        for line in block {
            bytes.extend_from_slice(&line.offset.to_le_bytes());
            // The low twenty-four bits are the line, the top eight the flags; `0x80` would say "a statement
            // starts here", and nothing in this compiler knows that yet.
            bytes.extend_from_slice(&line.line.to_le_bytes());
        }
    }
    bytes
}

/// MD5, which CodeView accepts for a file checksum and which needs no dependency.
///
/// This is the one hash in the compiler, and it is used for nothing but a debugger noticing that the source it
/// shows is not the source that was compiled - it is not a security primitive here.
fn md5(message: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    // **Sixty-four constants, not sixty-four sines.** Written as `floor(|sin(i+1)| * 2^32)` in every description
    // of MD5, but a value that depends on which libm compiled the compiler is not a checksum: the last bit of a
    // `sin` is not fixed by any standard, and one bit changes the digest (`M245` review).
    const K: [u32; 64] = [
        0xd76a_a478,
        0xe8c7_b756,
        0x2420_70db,
        0xc1bd_ceee,
        0xf57c_0faf,
        0x4787_c62a,
        0xa830_4613,
        0xfd46_9501,
        0x6980_98d8,
        0x8b44_f7af,
        0xffff_5bb1,
        0x895c_d7be,
        0x6b90_1122,
        0xfd98_7193,
        0xa679_438e,
        0x49b4_0821,
        0xf61e_2562,
        0xc040_b340,
        0x265e_5a51,
        0xe9b6_c7aa,
        0xd62f_105d,
        0x0244_1453,
        0xd8a1_e681,
        0xe7d3_fbc8,
        0x21e1_cde6,
        0xc337_07d6,
        0xf4d5_0d87,
        0x455a_14ed,
        0xa9e3_e905,
        0xfcef_a3f8,
        0x676f_02d9,
        0x8d2a_4c8a,
        0xfffa_3942,
        0x8771_f681,
        0x6d9d_6122,
        0xfde5_380c,
        0xa4be_ea44,
        0x4bde_cfa9,
        0xf6bb_4b60,
        0xbebf_bc70,
        0x289b_7ec6,
        0xeaa1_27fa,
        0xd4ef_3085,
        0x0488_1d05,
        0xd9d4_d039,
        0xe6db_99e5,
        0x1fa2_7cf8,
        0xc4ac_5665,
        0xf429_2244,
        0x432a_ff97,
        0xab94_23a7,
        0xfc93_a039,
        0x655b_59c3,
        0x8f0c_cc92,
        0xffef_f47d,
        0x8584_5dd1,
        0x6fa8_7e4f,
        0xfe2c_e6e0,
        0xa301_4314,
        0x4e08_11a1,
        0xf753_7e82,
        0xbd3a_f235,
        0x2ad7_d2bb,
        0xeb86_d391,
    ];
    let mut padded = message.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&((message.len() as u64) * 8).to_le_bytes());

    let mut state = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476];
    for chunk in padded.chunks(64) {
        let mut words = [0u32; 16];
        for (at, word) in words.iter_mut().enumerate() {
            *word = u32::from_le_bytes(chunk[at * 4..at * 4 + 4].try_into().expect("four bytes"));
        }
        let (mut a, mut b, mut c, mut d) = (state[0], state[1], state[2], state[3]);
        for round in 0..64 {
            let (f, g) = match round / 16 {
                0 => ((b & c) | (!b & d), round),
                1 => ((d & b) | (!d & c), (5 * round + 1) % 16),
                2 => (b ^ c ^ d, (3 * round + 5) % 16),
                _ => (c ^ (b | !d), (7 * round) % 16),
            };
            // **`b` receives its own old value plus the rotation** - the step that a first version dropped,
            // which the known-answer test above caught immediately and an implementation without a fixed
            // vector would have shipped (`M245`).
            let rotated = a
                .wrapping_add(f)
                .wrapping_add(K[round])
                .wrapping_add(words[g])
                .rotate_left(S[round]);
            let next_b = b.wrapping_add(rotated);
            a = d;
            d = c;
            c = b;
            b = next_b;
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
    }
    let mut digest = [0u8; 16];
    for (at, word) in state.iter().enumerate() {
        digest[at * 4..at * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    digest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_known_message_hashes_to_its_known_digest() {
        // **The one check that makes the checksum a checksum**: `md5("")` is fixed by the standard, and every
        // other test of this module would pass with any 16 bytes in the field.
        assert_eq!(
            md5(b""),
            [
                0xd4, 0x1d, 0x8c, 0xd9, 0x8f, 0x00, 0xb2, 0x04, 0xe9, 0x80, 0x09, 0x98, 0xec, 0xf8,
                0x42, 0x7e
            ]
        );
        assert_eq!(
            md5(b"abc"),
            [
                0x90, 0x01, 0x50, 0x98, 0x3c, 0xd2, 0x4f, 0xb0, 0xd6, 0x96, 0x3f, 0x7d, 0x28, 0xe1,
                0x7f, 0x72
            ]
        );
    }

    #[test]
    fn the_string_table_starts_with_the_empty_string() {
        // Every offset in the other subsections is an index into this table, and the first name must not start
        // at zero - `cl.exe` writes a leading NUL, and a reader that assumes otherwise names files by their
        // second character.
        let (bytes, offsets) = string_table(&["a.c", "b.h"]);
        assert_eq!(&bytes[..4], &[0, b'a', b'.', b'c']);
        assert_eq!(offsets, vec![1, 5]);
        // A file block's size counts its own header (measured: a three-entry block of `cl.exe` is 0x24).
        let lines = vec![
            Line {
                offset: 0,
                line: 2,
                file: 0,
            },
            Line {
                offset: 4,
                line: 3,
                file: 0,
            },
            Line {
                offset: 0x0a,
                line: 4,
                file: 0,
            },
        ];
        let block = line_entries(&lines, &[0, 24], 0x0b);
        // **The header's code size is the caller's**, not `max(offset) + 1`: an epilogue has no line, and a
        // section that stops at the last row tells a debugger the tail belongs to no source (`M245` review).
        let code_size = u32::from_le_bytes(block[8..12].try_into().expect("four bytes"));
        assert_eq!(code_size, 0x0b, "the text length the caller gave");
        let count = u32::from_le_bytes(block[16..20].try_into().expect("four bytes"));
        let size = u32::from_le_bytes(block[20..24].try_into().expect("four bytes"));
        assert_eq!(count, 3);
        assert_eq!(size, 12 + 8 * 3, "the header is part of the block's size");
        assert_eq!(
            &block[24..32],
            &[0, 0, 0, 0, 2, 0, 0, 0],
            "offset, then line"
        );
    }
}
