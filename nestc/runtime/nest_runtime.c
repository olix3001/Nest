/*
 * The Nest runtime, in one file.
 *
 * `std`'s side of a program: what `std` calls that has to be C — the
 * collector, `errno`, `setjmp` — and nothing a program without `std` needs.
 * Generated code refers to none of it; `std` does, through `extern("c")`
 * declarations, and a program built with `--no-std` is linked without this
 * file at all. What generated code itself calls that is not a Nest function is
 * in `nest_builtins.c`, which needs no C library.
 *
 * ## Why there is a shim at all
 *
 * `std`'s global allocator (`std/rt/alloc.nest`) allocates from the collector,
 * and could have called `GC_malloc` directly. It calls `nest_alloc` instead so
 * that which collector is linked is a **link-time** choice: another collector
 * is this file, edited, and relinked. Go and OCaml both put a shim here for the
 * same reason. The indirection costs nothing — these are one-line forwards the
 * C compiler inlines.
 *
 * ## Which collector
 *
 * Boehm (bdwgc), and nothing else. It is **conservative**: it
 * finds roots by scanning the stack and registers itself. Code built with
 * `-C gc=precise` also keeps a precise **shadow stack** and static root
 * tables for the collector that replaces Boehm
 * (`docs/src/content/docs/internals/gc.md`); until then only the
 * verification mode below reads them.
 *
 * ## Verifying the roots (`NEST_GC_VERIFY`)
 *
 * With `NEST_GC_VERIFY` set, every allocation and every `gc_collect()` first
 * walks the shadow stack and the static root tables and checks them: the
 * frame chain runs up the stack, every frame has a map, every map and
 * descriptor parses, and every reference is null or a plausible address — and,
 * under Boehm, one into the heap is inside an allocated object. A failure
 * prints what it found and aborts. At exit it prints how much it checked to
 * stderr, so a test can see that roots were found at all.
 *
 * ## Without a collector (`NEST_NO_GC`)
 *
 * A **temporary** bridge, not a supported configuration: `nest_alloc` is
 * `calloc`, `nest_free` is `free`, and nothing is ever collected. It is what a
 * machine without Boehm gets — Windows always, elsewhere with `NEST_GC=none`
 * (`nestc/build.rs`) — so that the compiler's tests and small programs run
 * there until the precise collector (`docs/src/content/docs/internals/gc.md`) replaces Boehm. A program
 * that allocates without bound grows without bound.
 *
 * ## Building
 *
 *   cc -c -O2 -I<bdwgc>/include nest_runtime.c -o nest_runtime.o
 *
 * and then link a Nest object against it:
 *
 *   nestc --emit obj -o prog.o prog.nest
 *   cc prog.o nest_runtime.o <bdwgc>/lib/libgc.a -o prog
 *
 * `nestc` does this itself for an ordinary build: `nestc/build.rs` finds the
 * collector, compiles this file into `libnest_runtime.a` beside the compiler,
 * and `nestc prog.nest` links against both. The commands above are what a
 * *different* runtime is substituted with, passed as `-C runtime=<path>`.
 *
 * ## Poisoning frees
 *
 * With `NEST_GC_POISON` set in the environment, `nest_free` fills the object
 * with `0xDB` and keeps it instead of releasing it. A program that reads an
 * object after the compiler freed it then reads garbage every time, rather than
 * only when the collector happens to have handed the memory out again. It is
 * how the escape analysis is tested (`design/lir.md` §5).
 */

#ifdef _WIN32
/* `getenv` is standard C; MSVC's headers deprecate it in favour of their own. */
#define _CRT_SECURE_NO_WARNINGS
#endif

#include <errno.h>
#include <setjmp.h>
#include <stdio.h>
#include <stdlib.h>
#include <stdint.h>
#include <string.h>

#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
/* `std/net`'s sockets: Winsock has them under their POSIX names. */
#pragma comment(lib, "ws2_32")
#include <fcntl.h>
#include <io.h>
#include <malloc.h>
#else
#include <dirent.h>
#include <sys/resource.h>
#include <unistd.h>
#endif

#ifdef NEST_NO_GC
/* The four calls the rest of this file makes of the collector, answered by the
 * C library's allocator. Nothing is collected; a free is a free. */
#define GC_malloc(n) calloc(1, (n))
#define GC_malloc_uncollectable(n) calloc(1, (n))
#define GC_free(p) free(p)
#define GC_gcollect() ((void)0)
#define GC_set_all_interior_pointers(b) ((void)0)
#define GC_INIT() ((void)0)
#if defined(_WIN32)
#define GC_size(p) _msize(p)
#elif defined(__APPLE__)
#include <malloc/malloc.h>
#define GC_size(p) malloc_size(p)
#else
#include <malloc.h>
#define GC_size(p) malloc_usable_size(p)
#endif
#else
#include <gc.h>
#endif

/* Whether `NEST_GC_POISON` was set when the program started. */
static int poison;

/* Allocate `n` zeroed bytes that the collector owns.
 *
 * Zeroed because a Nest value is never observed before it is written, and a
 * collector scanning uninitialized bytes would see addresses that were never
 * pointers. `n == 0` still returns a distinct address: a zero-length slice has
 * a valid pointer (`design/lir.md` §10). */
/* How much stack the overflow handler is left to run in. One page is plenty
 * for a `fputs` and an `abort`, and a whole one keeps the margin aligned. */
#define NEST_STACK_MARGIN 65536

static void gc_verify(void);
static int verify;

void *nest_alloc(size_t n) {
    if (verify) {
        gc_verify();
    }
    void *p = GC_malloc(n ? n : 1);
    if (!p) {
        fputs("nest: out of memory\n", stderr);
        abort();
    }
    return p;
}

/* The objects `gc_leak` was given and `drop` has not released: a set of
 * addresses, open-addressed with linear probing, in a block the collector scans
 * and never collects. That block is what keeps each of them alive.
 *
 * A set rather than a list because `nest_free` asks it about every pointer it
 * frees, and most of those were never leaked. */
static void **leaked;
static size_t leaked_len, leaked_cap;

static size_t leaked_slot(void *p) {
    size_t h = (size_t)p >> 3;
    h ^= h >> 17;
    h *= 0x9E3779B97F4A7C15u;
    return (h ^ (h >> 29)) & (leaked_cap - 1);
}

static void leaked_insert(void *p) {
    size_t i = leaked_slot(p);
    while (leaked[i] && leaked[i] != p) {
        i = (i + 1) & (leaked_cap - 1);
    }
    if (!leaked[i]) {
        leaked[i] = p;
        leaked_len++;
    }
}

/* Keep `p` alive until it is freed. Leaking it twice is leaking it once. */
void nest_gc_leak(void *p) {
    if (!p) {
        return;
    }
    if ((leaked_len + 1) * 2 > leaked_cap) {
        void **old = leaked;
        size_t old_cap = leaked_cap;
        leaked_cap = old_cap ? old_cap * 2 : 64;
        leaked = GC_malloc_uncollectable(leaked_cap * sizeof *leaked);
        if (!leaked) {
            fputs("nest: out of memory\n", stderr);
            abort();
        }
        memset(leaked, 0, leaked_cap * sizeof *leaked);
        leaked_len = 0;
        for (size_t i = 0; i < old_cap; i++) {
            if (old[i]) {
                leaked_insert(old[i]);
            }
        }
        GC_free(old);
    }
    leaked_insert(p);
}

/* Forget `p` if it was leaked. Deleting from a linearly probed table shifts the
 * entries after it back, so a lookup never stops early at the hole. */
static void leaked_remove(void *p) {
    if (!leaked_len) {
        return;
    }
    size_t i = leaked_slot(p);
    while (leaked[i] != p) {
        if (!leaked[i]) {
            return;
        }
        i = (i + 1) & (leaked_cap - 1);
    }
    leaked[i] = NULL;
    leaked_len--;
    for (size_t j = (i + 1) & (leaked_cap - 1); leaked[j]; j = (j + 1) & (leaked_cap - 1)) {
        void *q = leaked[j];
        size_t home = leaked_slot(q);
        /* `q` may move into the hole at `i` unless its home lies cyclically
         * in (i, j], where it would no longer be found. */
        if ((j > i && (home <= i || home > j)) || (j < i && home <= i && home > j)) {
            leaked[i] = q;
            leaked[j] = NULL;
            i = j;
        }
    }
}

/* Release `p`.
 *
 * This is a **hint**, and under a collector it is one the collector may ignore.
 * It is the instruction the escape analysis emits on its own (§5) and the one a
 * written `drop(p)` produces, so there is one of them rather than two. It is
 * also what ends a `gc_leak`. */
void nest_free(void *p) {
    if (!p) {
        return;
    }
    leaked_remove(p);
    if (poison) {
        memset(p, 0xDB, GC_size(p));
        return;
    }
    GC_free(p);
}

/* Run a collection now. `gc_collect()` in source. */
void nest_gc_collect(void) {
    if (verify) {
        gc_verify();
    }
    GC_gcollect();
}

/* ===< The precise roots >=== */

/* A shadow-stack frame, as `nestc/src/codegen/llvm/roots.rs` lays it out:
 * the caller's frame, the map of the safepoint this function waits at, then
 * the slots the map describes. */
struct nest_gc_frame {
    struct nest_gc_frame *prev;
    const uint32_t *map;
};

/* Both defined by every program (`nestc/src/lir/entry.rs`, `define_gc`): the
 * innermost frame, and a null-terminated list of the packages' static root
 * tables, each `(address, descriptor)` pairs ended by a null pair. */
extern struct nest_gc_frame *nest_gc_top;
extern void *const _NEroots[];

/* The descriptor encoding (`nestc/src/lir/gc_desc.rs`). */
enum { DESC_PTR = 0, DESC_SLICE = 1, DESC_DYN = 2, DESC_UNION = 3, DESC_ARRAY = 4 };

static size_t verify_checks, verify_frames, verify_roots, verify_statics;

static void verify_fail(const char *what, const void *where, const void *value) {
    fprintf(stderr, "nest: gc verify: %s (at %p, value %p)\n", what, where, value);
    abort();
}

/* One reference word. */
static void verify_ref(const void *where, const void *p) {
    verify_roots++;
    uintptr_t a = (uintptr_t)p;
    if (a == 0) {
        return;
    }
    if (a < 4096) {
        verify_fail("a reference into the first page", where, p);
    }
#if UINTPTR_MAX > 0xFFFFFFFFu
    if (a >> 56) {
        verify_fail("a reference that is not a user-space address", where, p);
    }
#endif
#if !defined(NEST_NO_GC) && defined(GC_VERSION_MAJOR) && \
    (GC_VERSION_MAJOR > 7 || (GC_VERSION_MAJOR == 7 && GC_VERSION_MINOR >= 6))
    if (GC_is_heap_ptr(p) && GC_base((void *)p) == NULL) {
        verify_fail("a reference into the heap but to no object", where, p);
    }
#endif
}

/* The word after the layout at `w`, checking nothing but its shape: an
 * inactive union variant, an empty array. */
static const uint32_t *skip_layout(const uint32_t *w, const uint32_t *limit, int depth) {
    if (depth > 64 || w >= limit) {
        verify_fail("a descriptor that does not parse", w, NULL);
    }
    uint32_t n = *w++;
    for (uint32_t i = 0; i < n; i++) {
        if (w + 2 > limit) {
            verify_fail("a descriptor that runs out", w, NULL);
        }
        uint32_t kind = w[0];
        w += 2;
        if (kind == DESC_UNION) {
            uint32_t variants = w[1];
            w += 2;
            for (uint32_t v = 0; v < variants; v++) {
                w = skip_layout(w + 2, limit, depth + 1);
            }
        } else if (kind == DESC_ARRAY) {
            w = skip_layout(w + 2, limit, depth + 1);
        }
    }
    return w;
}

/* Check the layout at `w` (`n Entry{n}`) against the object at `base`, and
 * return the word after it. `limit` bounds the descriptor. */
static const uint32_t *verify_layout(const unsigned char *base, const uint32_t *w,
                                     const uint32_t *limit, size_t size, int depth) {
    if (depth > 64 || w >= limit) {
        verify_fail("a descriptor that does not parse", w, base);
    }
    uint32_t n = *w++;
    for (uint32_t i = 0; i < n; i++) {
        if (w + 2 > limit) {
            verify_fail("a descriptor that runs out", w, base);
        }
        uint32_t kind = w[0], off = w[1];
        w += 2;
        if (off >= size && kind != DESC_ARRAY) {
            verify_fail("a descriptor entry past the object", w, base);
        }
        const unsigned char *at = base + off;
        switch (kind) {
        case DESC_PTR:
        case DESC_DYN: {
            void *p;
            memcpy(&p, at, sizeof p);
            verify_ref(at, p);
            break;
        }
        case DESC_SLICE: {
            void *p;
            size_t len;
            memcpy(&p, at, sizeof p);
            memcpy(&len, at + sizeof p, sizeof len);
            if (len != 0) {
                verify_ref(at, p);
            }
            break;
        }
        case DESC_UNION: {
            if (w + 2 > limit) {
                verify_fail("a union entry that runs out", w, base);
            }
            uint32_t width = w[0], variants = w[1];
            w += 2;
            uint64_t tag = 0;
            memcpy(&tag, at, width < 8 ? width : 8);
            uint64_t mask = width >= 8 ? ~(uint64_t)0 : (((uint64_t)1 << (width * 8)) - 1);
            for (uint32_t v = 0; v < variants; v++) {
                if (w + 2 > limit) {
                    verify_fail("a union variant that runs out", w, base);
                }
                uint64_t want = (uint64_t)w[0] | ((uint64_t)w[1] << 32);
                w += 2;
                if ((tag & mask) == (want & mask)) {
                    w = verify_layout(base, w, limit, size, depth + 1);
                } else {
                    w = skip_layout(w, limit, depth + 1);
                }
            }
            break;
        }
        case DESC_ARRAY: {
            if (w + 2 > limit) {
                verify_fail("an array entry that runs out", w, base);
            }
            uint32_t len = w[0], stride = w[1];
            w += 2;
            const uint32_t *after = w;
            for (uint32_t k = 0; k < len; k++) {
                after = verify_layout(at + (size_t)k * stride, w, limit, stride, depth + 1);
            }
            w = len ? after : skip_layout(w, limit, depth + 1);
            break;
        }
        default:
            verify_fail("a descriptor entry of no known kind", w, base);
        }
    }
    return w;
}

/* How far a descriptor may run, at most: a sanity bound, since nothing
 * stores a descriptor's length. */
#define GC_DESC_MAX 65536

static void gc_verify(void) {
    verify_checks++;
    size_t depth = 0;
    for (struct nest_gc_frame *f = nest_gc_top; f; f = f->prev) {
        verify_frames++;
        if (++depth > (1u << 24)) {
            verify_fail("a shadow stack that does not end", f, NULL);
        }
        if (f->prev && (uintptr_t)f->prev <= (uintptr_t)f) {
            verify_fail("a frame whose caller is below it on the stack", f, f->prev);
        }
        const uint32_t *map = f->map;
        if (!map) {
            verify_fail("a frame with no map", f, NULL);
        }
        if (map[1] != 0) {
            verify_fail("a frame map with flags", f, map);
        }
        const unsigned char *slots = (const unsigned char *)(f + 1);
        verify_layout(slots, map + 2, map + GC_DESC_MAX, map[0], 0);
    }
    for (void *const *t = _NEroots; *t; t++) {
        void *const *e = (void *const *)*t;
        for (; e[0]; e += 2) {
            verify_statics++;
            const uint32_t *desc = (const uint32_t *)e[1];
            if (!desc) {
                verify_fail("a static root with no descriptor", e, e[0]);
            }
            verify_layout((const unsigned char *)e[0], desc + 2, desc + GC_DESC_MAX, desc[0], 0);
        }
    }
}

static void verify_report(void) {
    fprintf(stderr, "nest: gc verify: %zu checks, %zu frames, %zu roots, %zu statics\n",
            verify_checks, verify_frames, verify_roots, verify_statics);
}

/* The arguments the process was started with, kept.
 *
 * They are stored rather than fetched on demand because there is nowhere to
 * fetch them from: nothing in C or POSIX hands a running program its own
 * `argv` back. The one moment it exists is the call to `main`, so that is where
 * these are taken from.
 *
 * The pointers are the startup's own and are not copied: they outlive every
 * Nest value that borrows them, which is what makes a `str` cut out of `argv`
 * safe to hold. */
/* Prepare the collector.
 *
 * Boehm wants `GC_INIT()` on the main thread before the first allocation on
 * some platforms, and it is harmless everywhere else. The synthesized entry
 * point (`nestc/src/lir/entry.rs`) calls this first, before any of the
 * program's own code.
 *
 * It takes **nothing**. It used to be handed `argc` and `argv` and keep them,
 * which put a decision about what a Nest program does with its arguments in the
 * one file that is supposed to know only about machines. They go to whoever
 * claims `#lang("start")` now — `std/sys` — and this prepares the collector,
 * which is a fact about the machine and is all of what belongs here. */
/* The lowest stack address a Nest function may run at.
 *
 * Deep recursion is otherwise a SIGSEGV: the guard page below the stack is hit
 * by whatever instruction happens to touch it first, and the process dies with
 * no indication of which function ran away. A Nest program reports its own
 * failures — an index past the end, an overflow, a failed assertion — and this
 * is the same thing one level down.
 *
 * It is a plain global rather than a function because the generated code reads
 * it in the prologue of every function that can recurse: a load and a compare
 * that a branch predictor gets right every time. Zero means "not set", which
 * disables the check — a program whose limit could not be read keeps running
 * rather than refusing to start.
 *
 * The program defines it (`nestc/src/lir/entry.rs`), because a program built
 * without `std` has no runtime and still has the check; the runtime only writes
 * it. */
extern uintptr_t _NEstack_floor;

/* Where the stack ends, from the current frame and the limit the OS reports.
 *
 * The margin is what the handler itself needs: by the time the check fails
 * there must still be enough stack under it to print a line and abort. */
#ifdef _WIN32
static void nest_stack_init(void) {
    ULONG_PTR low = 0, high = 0;
    GetCurrentThreadStackLimits(&low, &high);
    if (high - low < NEST_STACK_MARGIN * 2) {
        return;
    }
    _NEstack_floor = (uintptr_t)low + NEST_STACK_MARGIN;
}
#else
static void nest_stack_init(void) {
    struct rlimit rl;
    char here;
    uintptr_t sp = (uintptr_t)&here;
    if (getrlimit(RLIMIT_STACK, &rl) != 0) {
        return;
    }
    if (rl.rlim_cur == RLIM_INFINITY || rl.rlim_cur < NEST_STACK_MARGIN * 2) {
        return;
    }
    if ((uintptr_t)rl.rlim_cur >= sp) {
        return;
    }
    _NEstack_floor = sp - (uintptr_t)rl.rlim_cur + NEST_STACK_MARGIN;
}
#endif

/* The prologue check failed: this frame would run past the end of the stack. */
void nest_stack_overflow(void) {
    fputs("nest: stack overflow\n", stderr);
    abort();
}

void nest_init(void) {
    nest_stack_init();
#ifdef _WIN32
    /* The C library opens the standard streams in text mode, where writing a
     * newline puts a carriage return before it. `std` writes bytes and means
     * them. */
    _setmode(0, _O_BINARY);
    _setmode(1, _O_BINARY);
    _setmode(2, _O_BINARY);
#endif
    /* A sub-slice points into the middle of its array, and is all that may be
     * left of it. This is Boehm's default already; it is set here because the
     * language depends on it. */
    GC_set_all_interior_pointers(1);
    GC_INIT();
    poison = getenv("NEST_GC_POISON") != NULL;
    verify = getenv("NEST_GC_VERIFY") != NULL;
    if (verify) {
        atexit(verify_report);
    }
}

/* The environment, `NAME=value` per entry and NULL-terminated.
 *
 * **`environ`, not `main`'s third parameter.** `main` does receive one, and it
 * is a snapshot: `setenv` may replace the table outright, and a program that
 * read the snapshot would then not see a variable it had just set — which is
 * how this came to be written this way rather than the other. `environ` is the
 * live table, and it is what `getenv` itself reads.
 *
 * POSIX declares it in `<unistd.h>`; it is declared here instead because macOS
 * hides that declaration behind a feature macro while still exporting the
 * symbol to an executable. A Nest program built as a **shared library** on
 * macOS would not find it, which is the one case this does not cover and the
 * one `std` does not claim to support yet.
 *
 * It may be NULL, which reads as an empty environment. */
#ifdef _WIN32
/* The C library's table, which `_putenv` keeps current like `environ`. */
char **nest_envp(void) {
    return _environ;
}
#else
extern char **environ;

char **nest_envp(void) {
    return environ;
}
#endif

/* The last error a libc call reported.
 *
 * `errno` is **a macro**, not a symbol — C says so, and on a threaded platform
 * it expands to a call returning a per-thread location (`__error()` on macOS,
 * `__errno_location()` on Linux). So there is nothing for `extern("c")` to
 * declare: a Nest declaration of `errno` would name a symbol that does not
 * exist on either platform, and naming one of the two expansions would be
 * naming the wrong one on the other.
 *
 * Reading it through C, where the macro is what it is, is the only portable
 * answer. `std/sys` calls this immediately after a failed call, which is what
 * `errno` requires of anyone reading it. */
int nest_errno(void) {
    return errno;
}

/* The last instruction: `trap()` in source, and where a panic ends up.
 *
 * It does not return, and the backend marks every call to it `noreturn`, which
 * is what makes the `unreachable` after it a guarantee rather than a claim.
 *
 * It prints **nothing**. A trap is the machine instruction at the end of a
 * failure, not the failure's report: everything that has something to say —
 * a panic the program wrote, a trapped overflow, an index past the end — says
 * it through `core`'s panic handler first and only then arrives here. A
 * `trap()` called directly is a program asking to stop without a word, and
 * that is what it gets. */
void nest_trap(void) {
    abort();
}

/* ===< Guarding one call against a panic >===
 *
 * What a test binary needs and nothing else does: a way to call a function and
 * come back when it *failed*, so that one failing test does not end the run.
 *
 * A panic does not unwind (`design/lir.md`), so there is no stack to walk back
 * and no landing pad to arrive at — which leaves `setjmp`/`longjmp`, and leaves
 * it here, because `setjmp` only works in the frame that called it. A wrapper
 * in Nest would return before the jump could be taken.
 *
 * `core`'s panic handler calls `nest_guard_fail` after it has printed its
 * report and before it traps. With nothing guarding, that call returns and the
 * trap happens as it always did: an ordinary program is unchanged.
 *
 * Nothing between the two runs: a `defer` the failing call was holding does not
 * run, because there is no unwinding to run it. A test binary exits after its
 * suite, which is why that is affordable here and would not be in general. */
static jmp_buf nest_guard_buf;
static int nest_guard_armed = 0;

/* Call `fn`, returning 0 if it returned and 1 if it panicked.
 *
 * Not reentrant: one buffer, so a guarded call inside a guarded call would
 * return to the outer one. The runner below it makes no such call. */
int nest_guard_run(void (*fn)(void)) {
    /* The jump skips every frame's pop: the shadow stack's head is put back
     * as it was. `volatile`, because it lives across the `setjmp`. */
    struct nest_gc_frame *volatile top = nest_gc_top;
    if (setjmp(nest_guard_buf) != 0) {
        nest_guard_armed = 0;
        nest_gc_top = top;
        return 1;
    }
    nest_guard_armed = 1;
    fn();
    nest_guard_armed = 0;
    return 0;
}

/* Leave the guarded call, if there is one. Returns when there is not. */
void nest_guard_fail(void) {
    if (nest_guard_armed) {
        nest_guard_armed = 0;
        longjmp(nest_guard_buf, 1);
    }
}

/* ===< Directories >===
 *
 * `std/fs`'s `read_dir`, one name at a time. `struct dirent` is laid out
 * differently on Linux and macOS — `d_name` is 19 bytes in on one and 21 on the
 * other — so the name is read out of it here, in C, and nothing else about it
 * crosses. The name's storage is `readdir`'s, reused by the next call; `std`
 * copies it. */
#ifdef _WIN32
/* `FindFirstFile` hands back the first entry with the handle, so the first
 * `nest_dir_next` returns that one rather than asking for another. */
typedef struct {
    HANDLE find;
    WIN32_FIND_DATAA data;
    int pending;
} nest_dir;

void *nest_dir_open(const char *path) {
    size_t n = strlen(path);
    char *pattern = malloc(n + 3);
    if (!pattern) {
        return NULL;
    }
    memcpy(pattern, path, n);
    memcpy(pattern + n, (n && (path[n - 1] == '/' || path[n - 1] == '\\')) ? "*" : "/*", 3);
    nest_dir *d = malloc(sizeof *d);
    if (!d) {
        free(pattern);
        return NULL;
    }
    d->find = FindFirstFileA(pattern, &d->data);
    free(pattern);
    if (d->find == INVALID_HANDLE_VALUE) {
        free(d);
        errno = ENOENT;
        return NULL;
    }
    d->pending = 1;
    return d;
}

const char *nest_dir_next(void *dir) {
    nest_dir *d = dir;
    if (d->pending) {
        d->pending = 0;
        return d->data.cFileName;
    }
    return FindNextFileA(d->find, &d->data) ? d->data.cFileName : NULL;
}

int nest_dir_close(void *dir) {
    nest_dir *d = dir;
    int ok = FindClose(d->find);
    free(d);
    return ok ? 0 : -1;
}
#else
void *nest_dir_open(const char *path) {
    return opendir(path);
}

const char *nest_dir_next(void *dir) {
    struct dirent *e = readdir((DIR *)dir);
    return e ? e->d_name : NULL;
}

int nest_dir_close(void *dir) {
    return closedir((DIR *)dir);
}
#endif

/* ===< POSIX calls Windows does not have >===
 *
 * A **temporary** bridge, like `NEST_NO_GC`: `std/os/libc.nest` declares the
 * POSIX surface, and every one of its declarations is referenced from the
 * object a program compiles to, used or not. So that a program links on Windows
 * before `std` has a Windows backing of its own (a `sys` file per target), the
 * POSIX calls the C library there lacks are answered here: the ones with an
 * equivalent by that equivalent, and processes by failing with `ENOSYS`.
 * The ones the C library has under its old names (`open`, `read`, ...) need
 * nothing: `oldnames.lib` maps them. */
#ifdef _WIN32
int pipe(int fds[2]) {
    return _pipe(fds, 65536, _O_BINARY);
}

int setenv(const char *name, const char *value, int overwrite) {
    if (!overwrite && getenv(name)) {
        return 0;
    }
    return _putenv_s(name, value) == 0 ? 0 : -1;
}

int unsetenv(const char *name) {
    return _putenv_s(name, "") == 0 ? 0 : -1;
}

/* POSIX's `struct pollfd` holds an `int`, Winsock's a `SOCKET`, which is
 * pointer-wide: the same fields at different offsets, so they are copied. */
struct nest_pollfd {
    int fd;
    short events;
    short revents;
};

int poll(struct nest_pollfd *fds, unsigned long n, int timeout) {
    WSAPOLLFD *w = calloc(n ? n : 1, sizeof *w);
    if (!w) {
        errno = ENOMEM;
        return -1;
    }
    for (unsigned long i = 0; i < n; i++) {
        w[i].fd = (SOCKET)fds[i].fd;
        w[i].events = fds[i].events;
    }
    int r = WSAPoll(w, n, timeout);
    for (unsigned long i = 0; i < n; i++) {
        fds[i].revents = w[i].revents;
    }
    free(w);
    return r;
}

int fork(void) {
    errno = ENOSYS;
    return -1;
}

int waitpid(int pid, int *status, int options) {
    (void)pid;
    (void)status;
    (void)options;
    errno = ENOSYS;
    return -1;
}
#endif
