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
 *   value that is not a number: every one) — what shakes out a missing root.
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

/* `bytes` of zeroed memory aligned to `align` (a power of two, at least a
 * pointer), or the end of the program. The collector asks for whole blocks
 * and for each large object; it never asks for less than a block. */
uintptr_t nest_gc_pages(size_t bytes, size_t align) {
    void *p;
#ifdef _WIN32
    p = _aligned_malloc(bytes, align);
#else
    if (posix_memalign(&p, align, bytes) != 0) {
        p = NULL;
    }
#endif
    if (!p) {
        fputs("nest: out of memory\n", stderr);
        abort();
    }
    memset(p, 0, bytes);
    return (uintptr_t)p;
}

/* Give back what `nest_gc_pages` returned. */
void nest_gc_unpages(uintptr_t p) {
#ifdef _WIN32
    _aligned_free((void *)p);
#else
    free((void *)p);
#endif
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
 * `NEST_GC_STRESS`). */
size_t nest_gc_stress(void) {
    const char *s = getenv("NEST_GC_STRESS");
    if (!s) {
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
 * streams. `std/sys`'s start sequence calls it first, before any of the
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

/* ===< POSIX calls Windows does not have >===
 *
 * A **temporary** bridge: `std/os/libc.nest` declares the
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
