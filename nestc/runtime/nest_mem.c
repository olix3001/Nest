/*
 * `memcpy`, `memset`, `memmove` and `memcmp`, for a program linked without a C
 * library.
 *
 * The backend lowers a copy of an aggregate, a fill and a comparison of bytes
 * to calls to these four, as C compilers do, and a C library is what normally
 * answers them. A `--no-std` program that brings its own entry point is linked
 * without one, so these are linked in instead — and **only** then: in any other
 * program the C library's, which know the machine, are the ones used.
 *
 * Compiled with `-ffreestanding -fno-builtin` (`build.rs`), so that the loops
 * below are not recognized as the very calls they implement.
 */

#include <stddef.h>

void *memcpy(void *restrict dest, const void *restrict src, size_t n) {
    unsigned char *d = dest;
    const unsigned char *s = src;
    while (n--) *d++ = *s++;
    return dest;
}

void *memmove(void *dest, const void *src, size_t n) {
    unsigned char *d = dest;
    const unsigned char *s = src;
    if (d < s) {
        while (n--) *d++ = *s++;
    } else {
        d += n;
        s += n;
        while (n--) *--d = *--s;
    }
    return dest;
}

void *memset(void *dest, int c, size_t n) {
    unsigned char *d = dest;
    while (n--) *d++ = (unsigned char)c;
    return dest;
}

int memcmp(const void *a, const void *b, size_t n) {
    const unsigned char *x = a, *y = b;
    for (; n; n--, x++, y++) {
        if (*x != *y) return *x < *y ? -1 : 1;
    }
    return 0;
}
