/* bzip2: compress a fixed buffer, check the bytes, and decompress it back.
 *
 * Three claims, and the first is the one that matters:
 *
 *   1. the compressed stream is **byte for byte** what a clang build produces (a FNV-1a checksum of
 *      every compressed byte, and the length - bzip2 is deterministic, so this is a claim about bytes
 *      and not about behaviour);
 *   2. the stream decompresses back to the input;
 *   3. and a second, larger buffer of a different shape (a long run of one byte, where the run-length
 *      coder and the block sort both take their hardest path) survives the same round trip.
 *
 * Nothing is timed and nothing depends on the machine: the buffers are built from a fixed seed here,
 * so two builds of this file print the same four lines.
 */
#include <stdio.h>
#include <string.h>

#include "bzlib.h"

/* FNV-1a, because a length alone can agree while every byte differs. */
static unsigned long fingerprint(const unsigned char *bytes, int count) {
    unsigned long hash = 2166136261u;
    for (int i = 0; i < count; i++) {
        hash ^= bytes[i];
        hash *= 16777619u;
    }
    return hash;
}

/* A buffer with a fixed shape: runs, repetitions and enough variety that the block sort has something
   to sort. Built from an integer recurrence so it is the same in both builds. */
static int fill(unsigned char *buffer, int count, unsigned long seed) {
    static const char *words[] = {"bzip2", "xcc", "block", "sort", "huffman", "run", "length"};
    int at = 0;
    unsigned long state = seed;
    for (int word = 0; at < count; word++) {
        const char *text = words[word % 7];
        int length = (int)strlen(text);
        for (int i = 0; i < length && at < count; i++) {
            buffer[at++] = (unsigned char)text[i];
        }
        if (at < count) {
            buffer[at++] = ' ';
        }
        state = state * 1103515245u + 12345u;
        int run = (int)((state >> 16) % 40u);
        for (int i = 0; i < run && at < count; i++) {
            buffer[at++] = (unsigned char)('a' + (int)(state % 26u));
        }
    }
    return at;
}

int main(void) {
    static unsigned char input[6000];
    static unsigned char packed[12000];
    static unsigned char unpacked[12000];

    int length = fill(input, (int)sizeof input, 12345);

    unsigned int packed_length = (unsigned int)sizeof packed;
    int status = BZ2_bzBuffToBuffCompress((char *)packed, &packed_length, (char *)input,
                                          (unsigned int)length, 9, 0, 30);
    printf("compress status %d\n", status);
    printf("in %d out %u hash %08lx\n", length, packed_length,
           fingerprint(packed, (int)packed_length));

    unsigned int unpacked_length = (unsigned int)sizeof unpacked;
    status = BZ2_bzBuffToBuffDecompress((char *)unpacked, &unpacked_length, (char *)packed,
                                        packed_length, 0, 0);
    printf("decompress status %d same %d\n", status,
           unpacked_length == (unsigned int)length &&
                   memcmp(unpacked, input, (unsigned long)length) == 0);

    /* One byte, six thousand times: the run-length stage carries this and the block sort sees one
       distinct symbol. A wrong `nblockMAX` or a misplaced run boundary shows up here and not above. */
    memset(input, 'z', sizeof input);
    packed_length = (unsigned int)sizeof packed;
    status = BZ2_bzBuffToBuffCompress((char *)packed, &packed_length, (char *)input,
                                      (unsigned int)sizeof input, 1, 0, 30);
    unpacked_length = (unsigned int)sizeof unpacked;
    int back = BZ2_bzBuffToBuffDecompress((char *)unpacked, &unpacked_length, (char *)packed,
                                          packed_length, 0, 0);
    printf("runs status %d %d out %u hash %08lx same %d\n", status, back, packed_length,
           fingerprint(packed, (int)packed_length),
           unpacked_length == (unsigned int)sizeof input &&
                   memcmp(unpacked, input, sizeof input) == 0);
    return 0;
}
