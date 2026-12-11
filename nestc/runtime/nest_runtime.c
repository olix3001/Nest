/*
 * The Nest runtime, in one file.
 *
 * `std`'s side of a program: what `std` calls that has to be C — pages for
 * the collector, `errno`, `setjmp` — and nothing a program without `std`
 * needs. Generated code refers to none of it; `std` does, through
 * `extern("c")` declarations, and a program built with `--no-std` is linked
 * without this file at all. What generated code itself calls that is not a
 * Nest function is in `nest_builtins.c`, which needs no C library.
 *
 * ## The collector is not here
 *
 * `std`'s global allocator (`std/rt/alloc.nest`) is the precise collector in
 * `core/gc` (`packages/core/gc/`), written in Nest and compiled into the
 * program like the rest of `core`. What it needs of the machine is the
 * handful of `nest_gc_*` calls below: memory from the OS, its options from
 * the environment, the two globals every program defines for it (the shadow
 * stack's head and the static root tables), and a way to fail loudly. That is
 * the whole of the C floor the design asks for
 * (`docs/src/content/docs/internals/gc.md`); `std`'s start sequence installs
 * these as the collector's `Floor` (`std/rt/alloc.nest`).
 *
 * ## The collector's options
 *
 * Read once, from the environment, the first time the collector asks:
 *
 * - `NEST_GC_POISON`: a freed object (escape analysis, `drop`) is filled
 *   with `0xDB` and never reused, so a read after a wrong free sees garbage
 *   every time. It is how the escape analysis is tested (`design/lir.md` §5).
 * - `NEST_GC_VERIFY`: every allocation and every collection first walks and
 *   checks the shadow stack and the static root tables; at exit the counts
 *   are printed to stderr, so a test can see that roots were found at all.
 * - `NEST_GC_STRESS=<n>`: collect at every `n`th allocation (`1`, or any
 *   value that is not a number: every one; empty: never) — what shakes out
 *   a missing root.
 *
 * ## Building
 *
 *   cc -c -O2 nest_runtime.c -o nest_runtime.o
 *
 * and then link a Nest object against it:
 *
 *   nestc --emit obj -o prog.o prog.nest
 *   cc prog.o nest_runtime.o -o prog
 *
 * `nestc` does this itself for an ordinary build: `nestc/build.rs` compiles
 * this file into `libnest_runtime.a` beside the compiler, and `nestc prog.nest`
 * links against it. The commands above are what a *different* runtime is
 * substituted with, passed as `-C runtime=<path>`.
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
#include <sys/mman.h>
#include <sys/resource.h>
#include <unistd.h>
#endif

/* How much stack the overflow handler is left to run in. One page is plenty
 * for a `fputs` and an `abort`, and a whole one keeps the margin aligned. */
#define NEST_STACK_MARGIN 65536

/* ===< The collector's floor >===
 *
 * What `core/gc` asks of the machine. Every address crosses as a `uintptr_t`
 * (`usize` on the Nest side): none of it is a managed reference. */

/* A shadow-stack frame, as `nestc/src/codegen/llvm/roots.rs` lays it out:
 * the caller's frame, the map of the safepoint the function waits at, then
 * the slots the map describes. Only the head is touched here. */
struct nest_gc_frame {
    struct nest_gc_frame *prev;
    const uint32_t *map;
};

/* Both defined by every program (`nestc/src/lir/entry.rs`, `define_gc`): the
 * innermost frame, and a null-terminated list of the packages' static root
 * tables, each `(address, descriptor)` pairs ended by a null pair. */
extern struct nest_gc_frame *nest_gc_top;
extern void *const _NEroots[];

uintptr_t nest_gc_frames(void) {
    return (uintptr_t)nest_gc_top;
}

uintptr_t nest_gc_tables(void) {
    return (uintptr_t)_NEroots;
}

/* Pages come straight from the OS (`mmap` / `VirtualAlloc`), never from
 * `malloc`. Memory is handed out in units of `GC_UNIT` (the collector's block
 * size). A request of up to half a chunk is carved out of a 1 MiB chunk,
 * aligned to its own size and shared with other such requests (a bitmap of
 * its units says which are taken); a larger one gets a mapping of its own.
 * A chunk goes back to the OS when its last unit does, except one empty
 * chunk kept for the next request. */
#define GC_UNIT ((size_t)32768)
#define GC_CHUNK ((size_t)1 << 20)
#define GC_UNITS (GC_CHUNK / GC_UNIT)

static void gc_out_of_memory(void) {
    fputs("nest: out of memory\n", stderr);
    abort();
}

/* `bytes` (a multiple of the OS page) mapped from the OS, aligned to `align`
 * (a power of two), zeroed. */
static void *gc_map(size_t bytes, size_t align) {
#ifdef _WIN32
    /* `VirtualAlloc` aligns to the allocation granularity (64 KiB); past it,
     * reserve more, find the aligned start, and map exactly that. */
    void *p = VirtualAlloc(NULL, bytes, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
    if (p && ((uintptr_t)p & (align - 1)) == 0) {
        return p;
    }
    if (p) {
        VirtualFree(p, 0, MEM_RELEASE);
    }
    for (int tries = 0; tries < 16; tries++) {
        char *r = VirtualAlloc(NULL, bytes + align, MEM_RESERVE, PAGE_NOACCESS);
        if (!r) {
            break;
        }
        uintptr_t at = ((uintptr_t)r + align - 1) & ~(uintptr_t)(align - 1);
        VirtualFree(r, 0, MEM_RELEASE);
        p = VirtualAlloc((void *)at, bytes, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE);
        if (p) {
            return p;
        }
    }
    gc_out_of_memory();
    return NULL;
#else
    /* Map `align` more, then unmap the misaligned head and the rest of the
     * tail. */
    size_t len = bytes + align;
    char *r = mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (r == MAP_FAILED) {
        gc_out_of_memory();
    }
    uintptr_t at = ((uintptr_t)r + align - 1) & ~(uintptr_t)(align - 1);
    size_t head = at - (uintptr_t)r;
    if (head) {
        munmap(r, head);
    }
    size_t tail = len - head - bytes;
    if (tail) {
        munmap((char *)at + bytes, tail);
    }
    return (void *)at;
#endif
}

static void gc_unmap(void *p, size_t bytes) {
#ifdef _WIN32
    (void)bytes;
    VirtualFree(p, 0, MEM_RELEASE);
#else
    munmap(p, bytes);
#endif
}

/* A chunk: its base, and a bit per unit that is handed out. */
struct gc_chunk {
    uintptr_t base;
    uint32_t used;
};

/* The chunks, in an open-addressed table keyed by base (a power-of-two
 * capacity, at most half full), so a returned unit finds its chunk at once. */
static struct gc_chunk *gc_chunks;
static size_t gc_chunks_cap, gc_chunks_len;
static uintptr_t gc_spare; /* an empty chunk kept back, or 0 */
static size_t gc_hint;     /* where the last search for room ended */

/* The bits of `n` units (at most half a chunk's). */
static uint32_t gc_units(unsigned n) {
    return (1u << n) - 1;
}

static size_t gc_chunk_slot(uintptr_t base, size_t cap) {
    return (size_t)((base >> 20) * 0x9E3779B97F4A7C15ull) & (cap - 1);
}

static struct gc_chunk *gc_chunk_find(uintptr_t base) {
    if (gc_chunks_cap == 0) {
        return NULL;
    }
    size_t i = gc_chunk_slot(base, gc_chunks_cap);
    while (gc_chunks[i].base != 0) {
        if (gc_chunks[i].base == base) {
            return &gc_chunks[i];
        }
        i = (i + 1) & (gc_chunks_cap - 1);
    }
    return NULL;
}

static void gc_chunk_put(struct gc_chunk c) {
    if ((gc_chunks_len + 1) * 2 > gc_chunks_cap) {
        size_t cap = gc_chunks_cap ? gc_chunks_cap * 2 : 64;
        struct gc_chunk *to = calloc(cap, sizeof *to);
        if (!to) {
            gc_out_of_memory();
        }
        for (size_t j = 0; j < gc_chunks_cap; j++) {
            if (gc_chunks[j].base != 0) {
                size_t i = gc_chunk_slot(gc_chunks[j].base, cap);
                while (to[i].base != 0) {
                    i = (i + 1) & (cap - 1);
                }
                to[i] = gc_chunks[j];
            }
        }
        free(gc_chunks);
        gc_chunks = to;
        gc_chunks_cap = cap;
    }
    size_t i = gc_chunk_slot(c.base, gc_chunks_cap);
    while (gc_chunks[i].base != 0) {
        i = (i + 1) & (gc_chunks_cap - 1);
    }
    gc_chunks[i] = c;
    gc_chunks_len++;
}

static void gc_chunk_remove(struct gc_chunk *c) {
    size_t i = (size_t)(c - gc_chunks);
    gc_chunks[i].base = 0;
    gc_chunks_len--;
    /* Move the entries after the hole back into it if that is closer to
     * their home slot. */
    size_t j = i;
    for (;;) {
        j = (j + 1) & (gc_chunks_cap - 1);
        if (gc_chunks[j].base == 0) {
            return;
        }
        size_t home = gc_chunk_slot(gc_chunks[j].base, gc_chunks_cap);
        if (((j - home) & (gc_chunks_cap - 1)) >= ((j - i) & (gc_chunks_cap - 1))) {
            gc_chunks[i] = gc_chunks[j];
            gc_chunks[j].base = 0;
            i = j;
        }
    }
}

/* `n` contiguous free units of `c` starting at a multiple of `step`, or -1. */
static int gc_chunk_fit(const struct gc_chunk *c, unsigned n, unsigned step) {
    uint32_t want = gc_units(n);
    for (unsigned at = 0; at + n <= GC_UNITS; at += step) {
        if ((c->used & (want << at)) == 0) {
            return (int)at;
        }
    }
    return -1;
}

/* `bytes` of zeroed memory aligned to `align` (a power of two, at least a
 * pointer), or the end of the program. */
uintptr_t nest_gc_pages(size_t bytes, size_t align) {
    size_t size = (bytes + GC_UNIT - 1) & ~(GC_UNIT - 1);
    if (size == 0) {
        size = GC_UNIT;
    }
    if (size > GC_CHUNK / 2 || align > GC_CHUNK) {
        return (uintptr_t)gc_map(size, align > GC_UNIT ? align : GC_UNIT);
    }
    unsigned n = (unsigned)(size / GC_UNIT);
    unsigned step = align > GC_UNIT ? (unsigned)(align / GC_UNIT) : 1;
    for (size_t k = 0; k < gc_chunks_cap; k++) {
        size_t i = (gc_hint + k) & (gc_chunks_cap - 1);
        struct gc_chunk *c = &gc_chunks[i];
        if (c->base == 0) {
            continue;
        }
        int at = gc_chunk_fit(c, n, step);
        if (at >= 0) {
            gc_hint = i;
            c->used |= gc_units(n) << at;
            uintptr_t p = c->base + (uintptr_t)at * GC_UNIT;
            memset((void *)p, 0, size);
            return p;
        }
    }
    struct gc_chunk c;
    if (gc_spare) {
        c.base = gc_spare;
        gc_spare = 0;
    } else {
        c.base = (uintptr_t)gc_map(GC_CHUNK, GC_CHUNK);
    }
    c.used = gc_units(n);
    gc_chunk_put(c);
    memset((void *)c.base, 0, size);
    return c.base;
}

/* Give back the `bytes` at `p` that `nest_gc_pages(bytes, _)` returned. */
void nest_gc_unpages(uintptr_t p, size_t bytes) {
    size_t size = (bytes + GC_UNIT - 1) & ~(GC_UNIT - 1);
    if (size == 0) {
        size = GC_UNIT;
    }
    struct gc_chunk *c = gc_chunk_find(p & ~(uintptr_t)(GC_CHUNK - 1));
    if (!c || size > GC_CHUNK / 2) {
        gc_unmap((void *)p, size);
        return;
    }
    unsigned n = (unsigned)(size / GC_UNIT);
    unsigned at = (unsigned)((p - c->base) / GC_UNIT);
    c->used &= ~(gc_units(n) << at);
    if (c->used == 0) {
        uintptr_t base = c->base;
        gc_chunk_remove(c);
        if (gc_spare) {
            gc_unmap((void *)base, GC_CHUNK);
        } else {
            gc_spare = base;
        }
    }
}

/* The options, as bits: 1 `NEST_GC_POISON`, 2 `NEST_GC_VERIFY`. */
static int gc_verify_on;

uint32_t nest_gc_options(void) {
    uint32_t bits = 0;
    if (getenv("NEST_GC_POISON")) {
        bits |= 1;
    }
    if (getenv("NEST_GC_VERIFY")) {
        bits |= 2;
    }
    return bits;
}

/* Every how many allocations a collection is forced: 0 for never (no
 * `NEST_GC_STRESS`, or an empty one). */
size_t nest_gc_stress(void) {
    const char *s = getenv("NEST_GC_STRESS");
    if (!s || !*s) {
        return 0;
    }
    char *end;
    unsigned long long n = strtoull(s, &end, 10);
    if (end == s || n == 0) {
        return end == s ? 1 : 0;
    }
    return (size_t)n;
}

/* The collector found something that cannot be: say what, and stop. */
void nest_gc_fail(const char *what, uintptr_t where, uintptr_t value) {
    fprintf(stderr, "nest: gc: %s (at %p, value %p)\n", what, (void *)where,
            (void *)value);
    abort();
}

static size_t verify_checks, verify_frames, verify_roots, verify_statics;

static void verify_report(void) {
    fprintf(stderr, "nest: gc verify: %zu checks, %zu frames, %zu roots, %zu statics\n",
            verify_checks, verify_frames, verify_roots, verify_statics);
}

/* One verification pass is done (`NEST_GC_VERIFY`): add its counts to the
 * report printed at exit. */
void nest_gc_verified(size_t frames, size_t roots, size_t statics) {
    if (!gc_verify_on) {
        gc_verify_on = 1;
        atexit(verify_report);
    }
    verify_checks++;
    verify_frames += frames;
    verify_roots += roots;
    verify_statics += statics;
}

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

/* Prepare the process: the stack limit, and on Windows binary standard
 * streams and Winsock. `std/sys`'s start sequence calls it first, before any of the
 * program's own code, then installs the collector's floor; the collector
 * reads its options at its first allocation. */
void nest_init(void) {
    nest_stack_init();
#ifdef _WIN32
    /* The C library opens the standard streams in text mode, where writing a
     * newline puts a carriage return before it. `std` writes bytes and means
     * them. */
    _setmode(0, _O_BINARY);
    _setmode(1, _O_BINARY);
    _setmode(2, _O_BINARY);
    /* Winsock answers nothing until it is started, and `std/net` calls it
     * as POSIX's sockets, which need no such call. */
    WSADATA wsa;
    WSAStartup(MAKEWORD(2, 2), &wsa);
#endif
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

/* ===< Windows: what std's POSIX surface needs answered here >===
 *
 * `std/os/libc.nest` declares the POSIX surface, and on Windows most of it is
 * the C runtime's under its old names (`oldnames.lib` maps `open` to `_open`).
 * What is not is here: the calls it has with other integer widths, the ones it
 * lacks, and starting a process, which Windows does whole rather than by
 * `fork` and `exec`. `libc.nest` names each of these on Windows only. */
#ifdef _WIN32
#include <limits.h>

/* `_read` and `_write` count in `int`: a request is cut to what one fits,
 * which a caller sees as a short read or write, and the answer is widened
 * with its sign. */
intptr_t nest_read(int fd, void *buf, size_t n) {
    return _read(fd, buf, n > INT_MAX ? INT_MAX : (unsigned)n);
}

intptr_t nest_write(int fd, const void *buf, size_t n) {
    return _write(fd, buf, n > INT_MAX ? INT_MAX : (unsigned)n);
}

/* Both ends raw bytes, and neither inherited: a process started with one end
 * as its stdout is given that end by `nest_spawn`, and holds no other. */
int pipe(int fds[2]) {
    return _pipe(fds, 65536, _O_BINARY | _O_NOINHERIT);
}

/* `_putenv_s` keeps the C runtime's table and the process's own environment
 * (what a started process inherits) in step. It cannot hold an empty value:
 * setting one removes the variable. */
int setenv(const char *name, const char *value, int overwrite) {
    if (!overwrite && getenv(name)) {
        return 0;
    }
    return _putenv_s(name, value) == 0 ? 0 : -1;
}

int unsetenv(const char *name) {
    return _putenv_s(name, "") == 0 ? 0 : -1;
}

/* ===< Starting a process >===
 *
 * `CreateProcessW` takes one command line, not an `argv`: the arguments are
 * quoted into it the way the C runtime's startup splits them again
 * (`CommandLineToArgvW`'s rules), converted to UTF-16, and the program is the
 * first of them, searched for as Windows does (the program's own directory,
 * the working directory, the system's, then `PATH`; `.exe` added when it has
 * no extension).
 *
 * The child gets exactly three handles: this process's stdin and stderr, and
 * as stdout either this process's or the descriptor asked for. Each is
 * duplicated inheritable and named in the handle list, so nothing else this
 * process has open — the other end of a pipe above all — leaks into it. */

/* A growing byte buffer, for the command line. */
struct nest_buf {
    char *at;
    size_t len, cap;
};

static int nest_buf_put(struct nest_buf *b, const char *s, size_t n) {
    if (b->len + n + 1 > b->cap) {
        size_t cap = b->cap ? b->cap * 2 : 256;
        while (cap < b->len + n + 1) {
            cap *= 2;
        }
        char *to = realloc(b->at, cap);
        if (!to) {
            return -1;
        }
        b->at = to;
        b->cap = cap;
    }
    memcpy(b->at + b->len, s, n);
    b->len += n;
    b->at[b->len] = 0;
    return 0;
}

static int nest_buf_repeat(struct nest_buf *b, char c, size_t n) {
    for (size_t i = 0; i < n; i++) {
        if (nest_buf_put(b, &c, 1) < 0) {
            return -1;
        }
    }
    return 0;
}

/* One argument, quoted only when it needs to be: backslashes are literal
 * unless they come before a quote, so a run of them before a quote (or before
 * the closing one) is doubled. */
static int nest_quote(struct nest_buf *b, const char *arg) {
    if (*arg && !strpbrk(arg, " \t\n\v\"")) {
        return nest_buf_put(b, arg, strlen(arg));
    }
    if (nest_buf_put(b, "\"", 1) < 0) {
        return -1;
    }
    for (const char *p = arg;; p++) {
        size_t slashes = 0;
        while (*p == '\\') {
            slashes++;
            p++;
        }
        if (*p == 0) {
            if (nest_buf_repeat(b, '\\', slashes * 2) < 0) {
                return -1;
            }
            break;
        }
        if (*p == '"') {
            if (nest_buf_repeat(b, '\\', slashes * 2 + 1) < 0 || nest_buf_put(b, "\"", 1) < 0) {
                return -1;
            }
        } else if (nest_buf_repeat(b, '\\', slashes) < 0 || nest_buf_put(b, p, 1) < 0) {
            return -1;
        }
    }
    return nest_buf_put(b, "\"", 1);
}

/* `errno` for what `CreateProcessW` failed with. */
static int nest_errno_of(DWORD error) {
    switch (error) {
    case ERROR_FILE_NOT_FOUND:
    case ERROR_PATH_NOT_FOUND:
    case ERROR_INVALID_NAME:
    case ERROR_BAD_PATHNAME:
        return ENOENT;
    case ERROR_ACCESS_DENIED:
        return EACCES;
    case ERROR_NOT_ENOUGH_MEMORY:
    case ERROR_OUTOFMEMORY:
        return ENOMEM;
    case ERROR_BAD_EXE_FORMAT:
        return ENOEXEC;
    case ERROR_FILENAME_EXCED_RANGE:
        return ENAMETOOLONG;
    default:
        return EINVAL;
    }
}

/* The processes started and not yet waited for: an id is what `std` holds,
 * and the handle is what can be waited on. */
struct nest_child {
    DWORD pid;
    HANDLE process;
};

static struct nest_child *nest_children;
static size_t nest_children_len, nest_children_cap;

/* An inheritable copy of `h`, or NULL when there is nothing to copy. */
static HANDLE nest_inheritable(HANDLE h) {
    HANDLE copy = NULL;
    if (h == NULL || h == INVALID_HANDLE_VALUE) {
        return NULL;
    }
    if (!DuplicateHandle(GetCurrentProcess(), h, GetCurrentProcess(), &copy, 0, TRUE,
                         DUPLICATE_SAME_ACCESS)) {
        return NULL;
    }
    return copy;
}

/* Start `argv[0]` with `argv`, its stdout `fd` (or this process's when `fd` is
 * negative). The process id, or -1 with `errno` set. */
int nest_spawn(const char *const *argv, int fd) {
    struct nest_buf line = {0};
    for (size_t i = 0; argv[i]; i++) {
        if ((i && nest_buf_put(&line, " ", 1) < 0) || nest_quote(&line, argv[i]) < 0) {
            free(line.at);
            errno = ENOMEM;
            return -1;
        }
    }
    if (!line.at) {
        errno = EINVAL;
        return -1;
    }
    int wide_len = MultiByteToWideChar(CP_UTF8, 0, line.at, -1, NULL, 0);
    wchar_t *wide = wide_len > 0 ? malloc(sizeof(wchar_t) * (size_t)wide_len) : NULL;
    if (!wide) {
        free(line.at);
        errno = wide_len > 0 ? ENOMEM : EINVAL;
        return -1;
    }
    MultiByteToWideChar(CP_UTF8, 0, line.at, -1, wide, wide_len);
    free(line.at);

    HANDLE out = fd >= 0 ? (HANDLE)_get_osfhandle(fd) : GetStdHandle(STD_OUTPUT_HANDLE);
    HANDLE std[3] = {
        nest_inheritable(GetStdHandle(STD_INPUT_HANDLE)),
        nest_inheritable(out),
        nest_inheritable(GetStdHandle(STD_ERROR_HANDLE)),
    };
    HANDLE list[3];
    DWORD listed = 0;
    for (int i = 0; i < 3; i++) {
        if (std[i]) {
            list[listed++] = std[i];
        }
    }

    STARTUPINFOEXW si;
    memset(&si, 0, sizeof si);
    si.StartupInfo.cb = sizeof si;
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = std[0];
    si.StartupInfo.hStdOutput = std[1];
    si.StartupInfo.hStdError = std[2];
    DWORD flags = 0;
    SIZE_T size = 0;
    void *attrs = NULL;
    if (listed) {
        InitializeProcThreadAttributeList(NULL, 1, 0, &size);
        attrs = malloc(size);
        if (attrs && InitializeProcThreadAttributeList(attrs, 1, 0, &size)) {
            if (UpdateProcThreadAttribute(attrs, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, list,
                                          listed * sizeof(HANDLE), NULL, NULL)) {
                si.lpAttributeList = attrs;
                flags |= EXTENDED_STARTUPINFO_PRESENT;
            }
        }
    }

    PROCESS_INFORMATION pi;
    BOOL started = CreateProcessW(NULL, wide, NULL, NULL, listed != 0, flags, NULL, NULL,
                                  &si.StartupInfo, &pi);
    DWORD error = started ? 0 : GetLastError();
    if (si.lpAttributeList) {
        DeleteProcThreadAttributeList(attrs);
    }
    free(attrs);
    free(wide);
    for (int i = 0; i < 3; i++) {
        if (std[i]) {
            CloseHandle(std[i]);
        }
    }
    if (!started) {
        errno = nest_errno_of(error);
        return -1;
    }
    CloseHandle(pi.hThread);

    if (nest_children_len == nest_children_cap) {
        size_t cap = nest_children_cap ? nest_children_cap * 2 : 8;
        struct nest_child *to = realloc(nest_children, cap * sizeof *to);
        if (!to) {
            /* Running, and nothing to wait for it with: let it run. */
            CloseHandle(pi.hProcess);
            errno = ENOMEM;
            return -1;
        }
        nest_children = to;
        nest_children_cap = cap;
    }
    nest_children[nest_children_len].pid = pi.dwProcessId;
    nest_children[nest_children_len].process = pi.hProcess;
    nest_children_len++;
    return (int)pi.dwProcessId;
}

/* Wait for the process `nest_spawn` answered `pid` for, and write its exit
 * code to `code`. 0, or -1 with `errno` set: `ECHILD` for an id that is not
 * one of this process's children. */
int nest_wait(int pid, unsigned *code) {
    for (size_t i = 0; i < nest_children_len; i++) {
        if (nest_children[i].pid != (DWORD)pid) {
            continue;
        }
        HANDLE h = nest_children[i].process;
        nest_children[i] = nest_children[--nest_children_len];
        DWORD status = 0;
        if (WaitForSingleObject(h, INFINITE) != WAIT_OBJECT_0 || !GetExitCodeProcess(h, &status)) {
            CloseHandle(h);
            errno = EINVAL;
            return -1;
        }
        CloseHandle(h);
        *code = status;
        return 0;
    }
    errno = ECHILD;
    return -1;
}
#endif
