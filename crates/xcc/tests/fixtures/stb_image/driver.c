/* stb_image - a binary format decoded from a specification, against a recorded clang build.
 *
 * Every fixture before this one reads text, hashes bytes or talks to Windows. This one parses a
 * *file format*: PNG's chunk structure, its zlib stream, its filters and its per-pixel reconstruction,
 * out of `stb_image.h` - a single public-domain header that is the de-facto C decoder for a dozen
 * image formats and is compiled into more programs than any other file in this directory.
 *
 * What it exercises that the others do not: header-only C with `static` functions the linker must
 * drop, a lot of `unsigned char` arithmetic with the integer promotions doing real work, unaligned
 * reads through `memcpy`, `size_t` vs `int` comparisons, and a table-driven decoder whose answer is
 * a pixel buffer - so the oracle is not "it printed something" but "every byte of the image is the
 * one clang's build makes".
 */

#define STB_IMAGE_IMPLEMENTATION
#include "stb_image.h"

#include "image.h"

#include <stdio.h>

/* FNV-1a over the decoded pixels: the whole buffer in one number, so a single wrong byte anywhere
 * changes it. A printed checksum of the *pixels* is what makes this a fixture rather than a demo. */
static unsigned int hash_bytes(const unsigned char *bytes, int count) {
    unsigned int hash = 2166136261u;
    for (int i = 0; i < count; i++) {
        hash ^= (unsigned int)bytes[i];
        hash *= 16777619u;
    }
    return hash;
}

int main(void) {
    int width = 0;
    int height = 0;
    int channels = 0;

    /* Three asks, because the failure modes differ: the natural one, a forced 4-channel read (which
     * makes the decoder expand the image), and a truncated buffer (which must fail rather than read
     * past the end). */
    unsigned char *rgb = stbi_load_from_memory(image_png, (int)sizeof image_png, &width, &height,
                                               &channels, 0);
    if (rgb == 0) {
        printf("decode failed: %s\n", stbi_failure_reason());
        return 1;
    }
    printf("rgb %dx%d %d colours %08x\n", width, height, channels,
           hash_bytes(rgb, width * height * channels));
    stbi_image_free(rgb);

    unsigned char *rgba = stbi_load_from_memory(image_png, (int)sizeof image_png, &width, &height,
                                                &channels, 4);
    printf("rgba %dx%d %d colours %08x\n", width, height, channels,
           hash_bytes(rgba, width * height * 4));
    stbi_image_free(rgba);

    /* A PNG cut in half is a decode failure, and the buffer before it must not be read: what is
     * printed is the *reason*, so a decoder that read past the end and returned garbage would print
     * a hash instead. */
    unsigned char *half = stbi_load_from_memory(image_png, (int)sizeof image_png / 2, &width, &height,
                                                &channels, 0);
    printf("truncated %s\n", half == 0 ? "refused" : "accepted");
    if (half != 0) {
        stbi_image_free(half);
    }
    return 0;
}
