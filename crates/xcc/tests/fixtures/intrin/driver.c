/* intrin - the Microsoft intrinsics, against the toolset's own headers.
 *
 * Every fixture before this one was compiled with mingw's headers or with this compiler's bridges.
 * This one is compiled the way a Windows program is compiled on a machine that has the MSVC build
 * tools: `<windows.h>` from the SDK, `<intrin.h>` from the toolset's include directory or from the
 * bridge that shadows it, and not one line of the source written for either.
 *
 * What it exercises is the class of intrinsic where a wrong answer is *silent* - the class that
 * broke `xxhash`: `_umul128` taken as an implicit `int` lost the high half of the product and the
 * hash came out different from clang's build with nothing to see. So the mixing function is written
 * the way SipHash is written, with rotates, byte swaps and a population count, and every value it
 * prints is compared against clang's.
 */

#include <stdio.h>

#include <intrin.h>

/* The mixing round: two rotates, two adds, two xors and a multiply's high half. `_rotl64` on a
 * count of 0 and on a count of 32 are the two cases a shift-based substitute gets wrong. */
static unsigned long long mix(unsigned long long v0, unsigned long long v1) {
    unsigned long long high;
    v0 += v1;
    v1 = _rotl64(v1, 13);
    v1 ^= v0;
    v0 = _rotl64(v0, 32);
    _umul128(v0, 0x9E3779B97F4A7C15ull, &high);
    v0 ^= high;
    return v0 + v1;
}

int main(void) {
    unsigned long long state = 0x0123456789ABCDEFull;
    int i;
    for (i = 0; i < 8; i++) {
        state = mix(state, (unsigned long long)i + 1);
    }
    printf("state %016llx\n", state);

    /* The byte order a program writes to a file is not the one it holds: the exchange's header is
     * big-endian. Both are cast for `printf`, because gcc's header declares the 32-bit one as
     * `unsigned int` and clang's as `unsigned long` - the two oracles disagree about the type, not
     * about the bytes. */
    unsigned int word = 0x00010203u;
    printf("swap32 %08x swap64 %016llx\n", (unsigned int)_byteswap_ulong(word),
           (unsigned long long)_byteswap_uint64(state));

    /* A population count over 8 bits, then over the whole word. */
    printf("popcnt %d %d\n", (int)__popcnt(0xB5u), (int)__popcnt64(state));

    /* The lowest set bit, which an allocator needs: the mask decides whether the index is written,
     * so the zero case is a branch and not an instruction. **Only the return value of the zero case
     * is printed** - Microsoft documents the index as left untouched, and gcc's and clang's headers
     * each write something else (0 and -4 on this machine), so printing it would assert an undefined
     * result that the two oracles do not even agree on. */
    unsigned long index = 99;
    unsigned char found = _BitScanForward(&index, 0x4000u);
    printf("bsf %d %lu\n", (int)found, index);
    found = _BitScanForward(&index, 0u);
    printf("bsf-zero %d\n", (int)found);

    /* And the arithmetic a bit reader does: shift across two words, which is where a compiler that
     * takes the shift count from the wrong width gives the wrong half. */
    printf("shifts %016llx %016llx\n", __shiftright128(state, ~state, 4),
           __shiftleft128(state, ~state, 60));
    return 0;
}
