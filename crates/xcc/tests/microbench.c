/* A small, honest benchmark: what an optimiser buys on code a compiler can see through.
 *
 * **Run by hand, deliberately not a test.** A duration is not a gate - it depends on the machine -
 * so this file is here to make a number in `PLAN.md` reproducible rather than remembered:
 *
 *     xcc -o bench.exe microbench.c && time ./bench.exe        (this compiler's own back end)
 *     xcc --run --opt-level 1 microbench.c                     (Cranelift's optimising path)
 *     clang -O2 -o bench.exe microbench.c && time ./bench.exe  (the reference)
 *
 * Measured 2026-12-01: 343 / 277 / 197 ms, every one printing the same three numbers - which is what
 * makes the comparison fair, and is why the program prints them at all.
 *
 * Three shapes, because `-O2` wins them for different reasons:
 *   - `mix` is a tight integer loop, which is where register allocation, strength reduction and
 *     loop-invariant hoisting show up;
 *   - `bytes` walks memory, where `-O2` vectorises and this compiler does not;
 *   - `calls` is a function called in a loop, where inlining decides everything.
 *
 * Nothing here is a claim about a real program; it is a claim about the two ends of the range.
 */

#include <stdio.h>
#include <stdlib.h>

static unsigned int mix(unsigned int state) {
    for (int i = 0; i < 40000000; i++) {
        state = state * 1664525u + 1013904223u;
        state ^= state >> 13;
        state += (unsigned int)i;
    }
    return state;
}

static unsigned int bytes(unsigned char *buffer, int count) {
    unsigned int sum = 0;
    for (int i = 0; i < count; i++) {
        buffer[i] = (unsigned char)(i * 7);
    }
    for (int i = 0; i < count; i++) {
        sum += buffer[i];
    }
    return sum;
}

static int add3(int a, int b, int c) { return a + b + c; }

static int calls(int n) {
    int total = 0;
    for (int i = 0; i < n; i++) {
        total += add3(i, i + 1, i + 2);
    }
    return total;
}

int main(void) {
    unsigned char *buffer = malloc(4 * 1024 * 1024);
    if (buffer == NULL) {
        return 1;
    }
    printf("mix   %u\n", mix(12345u));
    printf("bytes %u\n", bytes(buffer, 4 * 1024 * 1024));
    printf("calls %d\n", calls(30000000));
    free(buffer);
    return 0;
}
