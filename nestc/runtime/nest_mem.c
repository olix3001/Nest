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

#if defined(_WIN32)
/* Two more that a Windows object asks the C library for, whatever it does:
 * `_fltused`, which every object touching a float references so that the
 * library's floating-point support is linked, and `__chkstk`, which a
 * function with a frame bigger than a page calls first to touch each page of
 * it in order, so that the stack's guard page is hit and moved rather than
 * skipped. */
int _fltused = 0;

#if defined(__x86_64__)
/* Probes `rax` bytes below the caller's stack pointer, a page at a time, and
 * leaves every register as it was — the frame itself is the caller's to
 * allocate. */
__asm__(
    ".text\n"
    ".globl __chkstk\n"
    "__chkstk:\n"
    "    pushq %rcx\n"
    "    pushq %rax\n"
    "    cmpq $0x1000, %rax\n"
    "    leaq 24(%rsp), %rcx\n"
    "    jb 1f\n"
    "2:\n"
    "    subq $0x1000, %rcx\n"
    "    testq %rcx, (%rcx)\n"
    "    subq $0x1000, %rax\n"
    "    cmpq $0x1000, %rax\n"
    "    ja 2b\n"
    "1:\n"
    "    subq %rax, %rcx\n"
    "    testq %rcx, (%rcx)\n"
    "    popq %rax\n"
    "    popq %rcx\n"
    "    retq\n");
#endif
#endif
