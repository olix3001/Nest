---
title: The precise collector (design)
description: How Nest replaces Boehm with a precise, moving collector — roots, heap layout, interior pointers, pinning for C, and the plan to build it.
---

Status: **steps 1b–1e implemented** (1e: the non-moving collector). Every program with `std` now allocates from the precise
mark-sweep collector in `packages/core/gc/`, on every platform; Boehm and the
`NEST_NO_GC` stand-in are gone from the compiler and the runtime. This page is
the design and the order it is built in.

## Goals

- **Precise**: the collector knows every reference. No stack scanning, no
  guessing, no "looks like a pointer".
- **Moving**: a young generation is evacuated (copied), which gives bump
  allocation, compaction and cheap death for short-lived objects.
- **Portable**: the same design on Linux, macOS, Windows, wasm32 and a no-std
  target. Nothing may depend on stack unwinding, signal handlers or a C library
  feature one of those lacks.
- **Explicit at the C boundary**: an address C holds is either pinned or the
  compiler says something.

Non-goals for the first version: threads (the runtime is single-threaded
today), concurrent or incremental marking, finalizers.

## What already exists

- **Precise live sets.** `nestc/src/lir/safepoint.rs` annotates every call,
  allocation and loop back edge with `Safepoint { live: Vec<LocalId> }`
  (`nestc/src/lir/mod.rs`): the locals of a *root type* that are read after
  that point. `live` doubles as the list of `reloc` redefinitions — each live
  local is a new definition after the safepoint — so no LIR pass can move a
  load of a reference across a point where the object may have moved. This is
  the expensive half of a precise collector and it is done.
- **What counts as a root** is `Roots::is_root` there: a `*T` (except a
  vtable pointer), a slice / `str` (`{ptr, len}`), a `dyn`, and any aggregate
  holding one, enums included when a variant does. A `c.ptr.<T>` is
  `struct { addr: usize }` and is deliberately **not** a root.
- **The shadow stack (step 1c).** Under `-C gc=precise` (the default),
  `safepoint.rs` gives each function holding a root across a call a
  `GcFrame` (register vs memory roots), and `nestc/src/codegen/llvm/roots.rs`
  lowers it as described below. Each build emits its static root table, and a
  program defines `nest_gc_top` and the table list `_NEroots`;
  `NEST_GC_VERIFY=1` makes the collector walk and check it at every
  allocation.
- **The write barrier (step 1d).** Under `-C gc=precise`,
  `nestc/src/lir/barrier.rs` marks every store of a reference through a `.*`
  (and every `memcpy` into a slice of references) with `Stmt::barrier`, and
  codegen follows the store with `_NEbarrier(slot, bytes)`. A program defines
  `_NEbarrier` beside the allocator's slots (`entry::forward_allocator`), as
  a forward to the claim of `#lang("gc_barrier")` (the collector's), or a
  no-op when nothing claims it.
- **Type descriptors (step 1b).** Every `new` / `make` passes the allocated
  type's descriptor to the `#lang("global_allocator")` (`core/mem/alloc.nest`,
  `alloc(desc, size, align)`); `nestc/src/lir/gc_desc.rs` builds them.
- **Early frees**: escape analysis (`lir::escape`) and `drop(p)` both lower to
  one `drop` instruction → `Allocator.free`. Intrinsics `gc_collect`,
  `gc_keep_alive`, `gc_pin`, `gc_leak` exist (spec §6.4.1); `gc_pin` and
  `gc_keep_alive` are no-ops while nothing moves.
- **The collector (step 1e, non-moving).** `packages/core/gc/` — see
  [As implemented (1e)](#as-implemented-1e) below.
- Every local has an `alloca` slot in codegen (`unit.rs`, `slots`), promoted by
  LLVM's `mem2reg` when nothing takes its address.

## Decision 1: roots through a precise shadow stack

Two candidates.

**LLVM statepoints** (`gc "statepoint-example"`, `RewriteStatepointsForGC`,
parse `.llvm_stackmaps`). Zero cost when no collection happens, and RS4GC tracks
base/derived pairs for us. Against it:

- it needs a **stack walker**: return addresses → stack map records, which
  means forced frame pointers or an unwinder on every target, a different
  section-start trick per object format (ELF `__start_`, Mach-O `section$start`,
  COFF grouped sections), and code to parse the format — in the collector;
- **wasm32 is in `ARCHES`** and has no statepoints at all (no walkable stack);
- RS4GC recomputes liveness itself from `addrspace(1)` pointers, so the LIR live
  sets would be thrown away, and every pointer-producing construct in `unit.rs`
  (GEPs by byte offset, `inttoptr` in `transmute`, `c.ptr`) has to be audited
  for address-space correctness;
- it is the least exercised path in LLVM.

**A shadow stack**, written by our own codegen from the LIR live sets (not
LLVM's `gc "shadow-stack"`, which keeps every root slot live for the whole
function). Works identically on every target, no-std and wasm included; the
collector walks a linked list; easy to debug. The cost is a store per live root
before a safepoint and a load after, and a frame push/pop per function that has
roots.

**Choice: the shadow stack**, because portability (Windows, wasm32, no-std) is
a goal and statepoints fail it, and because the precise LIR live sets keep its
cost low. The lowering is confined to codegen; statepoints remain possible later
as a per-target optimization behind the same runtime interface.

### Frame layout

A function with at least one root local gets, in its entry block:

```text
struct Frame {          // an alloca
    prev:  *Frame       // the caller's frame
    map:   *FrameMap    // which slots are live *at the current safepoint*
    slots: [N]word      // root storage
}
```

and pushes it: `frame.prev = nest_gc_top; nest_gc_top = &frame` (a global,
thread-local once threads exist). Every return path pops it. A trap does not
unwind, so nothing is needed there; `nest_guard_run` (`setjmp`/`longjmp` for
tests) saves and restores `nest_gc_top`.

Root locals get slot ranges (an aggregate takes as many words as it has).
Two kinds:

- **Register roots** (address never taken — the common case): at each safepoint,
  codegen stores the live values into their slots, stores the safepoint's
  `FrameMap` pointer into `frame.map`, makes the call, then **reloads** every
  live value from its slot. The reload *is* the LIR `reloc`. Between
  safepoints the value stays in a register.
- **Memory roots** (address taken, or an aggregate LIR keeps in memory): the
  local's storage *is* its slot range for the whole function, zeroed on entry,
  and every safepoint map lists it. No copy, because a callee may write through
  the address.

A `FrameMap` is a constant global emitted per safepoint: slot count plus, for
each live slot range, a type descriptor (below) describing which words are
references. Safepoints with identical maps share one global.

As implemented (1c): a frame map is literally a descriptor of the slot area,
`size 0 n Entry{n}` (`gc_desc::frame_map`), with offsets relative to `slots`
— the collector scans a frame with the code that scans an object. Slots are
laid out at each root's own alignment; the frame is zeroed on entry and
register-root slots are zero-initialized, so a root live before its first
write is null rather than stack garbage. A frame is pushed with an empty map,
so walking it before its first safepoint is harmless. The copy back after a
call happens *before* the call's result is stored (the destination may be
inside a root), and an `sret` result goes through scratch storage when roots
are pending. Back edges get no stores yet: nothing collects there until 1h's
polls. A function whose roots are never live across a call gets no frame.

### Fewer safepoints

Codegen may skip a safepoint (no stores, no reloads) when the callee cannot
collect: an `extern("c")` function, an intrinsic that does not allocate, or a
Nest function proven `nogc` by a simple bottom-up call-graph pass (no allocation,
no indirect call, only `nogc` callees). Back-edge safepoints become a poll:
`if nest_gc_requested { nest_gc_safepoint() }`, with the stores and reloads on
the slow path only. This pass is an optimization and lands after correctness.

### Statics and other roots

A `#static` whose type is a root type is a root (spec §2 says statics are not
traced — that sentence changes: `Lazy.<T>` and caches put heap pointers in
statics). Each package's LIR emits a constant table
`_NEroots.<package>: [(addr, descriptor)]`, and the synthesized entry
(`nestc/src/lir/entry.rs`) passes the list of the program's tables to
`nest_gc_init`. Per-package tables avoid object-format section tricks.

As implemented (1c): each *build* emits one table, `_NEroots.<package>` (an
empty name for a program's own files), even when it is empty, ended by a null
pair. Instead of a call, every program defines two globals the runtime reads by
name (`entry::define_gc`): `nest_gc_top` and `_NEroots`, a null-terminated list
of its own table and each linked library's. That works with no synthesized
entry at all (a program claiming `#lang("start")`), and the tables are data
the collector can read whenever it starts.

Other roots: the `gc_leak` set (runtime-owned), the pin table, and
`nest_gc_top`.

## Decision 2: heap layout

### Object header and type descriptors

Every object has a one-word header:

```text
header = descriptor pointer | low tag bits
         (tag: 0 = live, 1 = forwarded → upper bits are the new address,
          2 = pinned, 4 = marked (mature space))
```

Objects are 16-byte aligned, which leaves the low four bits for tags.
`make.<[]T>(n)` objects carry a second word: the element count.

A **type descriptor** is a constant global the compiler emits per type that
is allocated (implemented in step 1b, `nestc/src/lir/gc_desc.rs`). It is a
`[N]u32` — the same on every pointer width and byte order — whose first three
words Nest reads as `core.mem.Desc { size, flags, n }`:

```text
Desc   := size flags Layout
  size   bytes of the object (of one element, for a `make`)
  flags  bit 0 ARRAY: a `make`; `count` elements of `size` bytes each
Layout := n Entry{n}
Entry  := kind offset [extra]           offsets in bytes
  0 PTR    a *T (base or interior pointer)
  1 SLICE  a slice's / str's data pointer; length in the next word;
           not traced when the length is 0
  2 DYN    a dyn's data pointer (the vtable word is not traced)
  3 UNION  an enum, offset = its tag's. extra: width nvariants,
           then per variant: tag_lo tag_hi Layout (same base as the UNION)
  4 ARRAY  an inline [len]T. extra: len stride Layout (element-relative)
```

Enums need the tagged-union form: the flattened payload is `[N]u8` and which
words are references depends on the tag. Only variants holding a reference are
listed; a tag none matches holds none. A nested enum or array is a nested
entry, so the encoding stays linear in the type's size. A descriptor with no
references is `size flags 0` and the collector never scans the object (large
byte buffers, strings).

Layouts are LIR's flattened types (from `nestc/src/ir/layout.rs`); a pass over
the finished LIR gives each `new` / `make` its descriptor as a first operand
(`$new(&desc.T)`, `$make(&desc.[]T, n)`), and the backend passes it on. The
descriptors of statics and frame maps (step 1c) reuse the same `Layout`
encoding.

### Spaces

- **Nursery**: a list of 32 KiB blocks, bump-allocated. Minor collection
  evacuates survivors (Cheney scan) to the mature space. Blocks are the unit so
  that a block holding a pinned object can stay where it is (below).
- **Mature space**: non-moving mark-sweep over size-class blocks with free lists
  (segregated fits). Moving the old generation (compaction) is a later step;
  the first version moves only the young.
- **Large objects** (> 8 KiB): allocated straight into a non-moving large-object
  space, one OS allocation each, mark-sweep.
- **Remembered set**: a mature or large object written to hold a nursery
  reference must be recorded. Codegen emits a **write barrier** on every store of
  a reference into the heap (not into a stack slot):
  `if (obj is mature && value is young) remember(obj)` — a card table (one byte
  per 512 bytes of mature space) keeps it to a few instructions.

As implemented (1d): `lir::barrier` marks the stores and the backend calls
`_NEbarrier(slot: *u8, bytes: usize)` **after** the store (after the call, for
a call whose destination is a heap place, since the object may have moved
during it) with the address and size written, so a store of a struct holding
several references, or a `memcpy` of a slice of them, is one call covering
every card it touches. No value filter is passed: the collector checks that
`slot` is in its mature or large space, and the address may as well be a stack
slot (a non-escaping `&x`) or a static, which it ignores. Stores into a frame
slot or a static (a place with no `.*`) get none — both are roots, read in
full at every collection. `memset` gets none: a byte pattern creates no young
reference. The call is out of line for now; 1f may inline the card mark
(`cards[(slot - base) >> 9] = 1` plus a range check) in codegen.

The elision: a store through a local holding an object `new` / `make` made
**in the same block with no safepoint since** (copies of that local into
temporaries count, a local whose address is taken never does, and the place
may go through only that one `.*`) gets no barrier. The collector's half of
that bargain: an object allocated outside the nursery (the large-object
space, or the mature space when 1e has no nursery yet) must start with its
cards dirty, or be treated as remembered until the next collection, because
its first stores are never barriered.

### Allocation and triggering

- The allocation fast path is inline in Nest: bump `cursor`, compare to `limit`,
  write the header. The slow path calls `nest_gc_alloc_slow`.
- A minor collection runs when the nursery is exhausted (nursery size fixed,
  e.g. 4 MiB, tunable by `NEST_GC_NURSERY`). A major collection runs when the
  mature + large heap has grown by a factor (2×) since the last major one.
  `gc_collect()` forces a major one.
- Memory comes from the OS in 1 MiB chunks (`mmap` / `VirtualAlloc`), or from a
  no-std program's own `page_source` hook.

### The allocator interface changes

`Allocator.alloc(size, align)` gained the descriptor in step 1b:
`alloc(desc: *Desc, size: usize, align: usize)`, with `Desc` in `core/mem`
(the collector package of step 1e can re-export it). A non-collecting allocator
(bump, arena) ignores it. Whether codegen emits shadow-stack frames and write
barriers is a build setting, `-C gc=precise|none`, recorded in every `.nlib` and
checked at link (mixing is an error): a no-std program with a bump allocator
pays nothing.

As implemented (after 1d): a `--no-std` *program* defaults to `gc=none`
(`-C gc=precise` opts in); a library defaults to `precise` either way, since a
collecting program may link it. The link check is one-way: a `precise` build
refuses a `none` library (its frames would be missing), but a `none` build may
read a `precise` library (`Session::precise_libraries`) and then still defines
`nest_gc_top` and `_NEbarrier` for it — that is how a `--no-std` program uses
a `core` built as a library. A `gc=none` library that claims
`#lang("collector")` is exempt (its `.nlib` settings say `collector=true`), so
a collector may be its own package; the one in `core` does not need it, since
the compiler compiles the directory of the `#lang("collector")` claim as if
under `gc=none` whatever the build's mode (below).

### `drop`, frees and finalizers

`drop(p)` and escape-analysis frees stay hints. In the nursery a free is ignored
(the object dies for free at the next minor collection); in the mature and large
spaces it returns the cell to its free list immediately, after checking `p`
points at an object start. `NEST_GC_POISON` keeps its meaning (fill, do not
reuse). There are **no finalizers**: a file or socket is closed by `defer` /
`close`, and that stays the language's answer.

## Decision 3: interior and derived pointers

References that point inside an object: a sub-slice `s[2..]`, a `str` cut out
of another, `&p.*.field`, `&xs[i]`, a closure's environment pointer is a base
pointer (no issue), a `dyn`'s data pointer may be interior.

- Every block keeps an **object-start bitmap** (one bit per 16 bytes). Given any
  address inside a block, the collector finds the containing object by scanning
  the bitmap backward — a few word operations with `clz`. Block lookup is
  `addr & ~(BLOCK-1)` plus a check that the block belongs to the heap
  (a chunk table); addresses outside the heap (string literals in `.rodata`,
  vtables, stack addresses from a non-escaping `&x`, C memory) are left alone.
- Relocating a derived reference preserves its offset:
  `new = forward(base) + (addr - base)`.
- **One-past-the-end**: a slice `xs[len..]` has a pointer just past its object,
  which may be the start of the *next* object. Rule: the collector does not
  trace a slice whose length is 0 (it cannot be dereferenced). Its pointer is
  then unspecified-but-non-null after a collection. This needs one sentence in
  spec §10 / §3 (an empty slice's pointer has no identity). A `*T` can never be
  one-past-the-end, so `*T` references are always looked up as-is.

Descriptors tag each reference word with its kind, so the collector knows a
slice pointer from a plain pointer.

## Decision 4: pinning and the C boundary

### When an address is unsafe to hand to C

Single-threaded, a collection only happens at a safepoint in Nest code. A C call
that does not call back into Nest therefore cannot see its argument move during
the call — but **it can if it calls back** (a callback that allocates), and the
moment threads exist any C call can (a collection on another thread does not
wait for a thread "in native"). And an address C *keeps* after returning is
wrong as soon as the object moves.

### `Pin.<T>`: a scope-bound handle (recommended)

In `core/mem` (re-exported from `std`), because FFI is in `core/c` and no-std
programs use it too:

```nest
mem :: import <core/mem>
c   :: import <core/c>

let buf := make.<[]u8>(4096)
let pin := mem.pin(buf)          // Pin.<[]u8>: the object cannot move now
defer pin.release()
c_read(fd, pin.c_ptr(), buf.len()) // c.ptr.<u8>, valid while `pin` is held
```

- `pin(x)` sets the header's pinned bit and records the object in the pin table
  (a counted set, so nested pins work). A pinned nursery object's **block** is
  not evacuated at the next minor collection: it is promoted in place into the
  mature space (the block becomes a mature block whose other, unpinned survivors
  are still evacuated). `release()` drops the count.
- `Pin.<T>` is a root for as long as it is live (it holds the reference), so a
  pinned object is also kept alive — which fixes the `gc_keep_alive` footgun for
  the common case.
- `Pin.c_ptr()` is the sanctioned way to get a `c.ptr.<T>` of a managed object.
- Allocation that is never moved, for buffers C keeps for a long time:
  `mem.new_pinned.<T>()` / `mem.make_pinned.<[]T>(n)` allocate straight into the
  mature/large space with the pinned bit set; they return a `Pin.<T>` whose
  `release` makes the object collectible again (when unreachable).
- `gc_pin(x)` (spec §6.4.1) becomes `pin(x)` without the handle (a permanent
  pin), kept for compatibility.

Alternatives considered: making every object passed to C non-moving at
allocation (requires knowing at `new` time — impossible in general);
mostly-copying (Bartlett) conservative pinning of anything C might hold —
precise is the goal; a `fixed` block (C#) — `Pin` with `defer` is the same thing
without new syntax.

### The compile-time check

A lint in sema (`nestc/src/sema/`), reported as a **warning** by default
(promotable to an error with a `#deny(unpinned_c_pointer)`-style attribute once
lint levels exist):

1. `c.from_ptr(p)` where `p` is a managed `*T` → warning: *"`p` is a managed
   pointer; the collector may move its object while C holds this address. Pin
   it (`mem.pin(p).c_ptr()`) or use `c.from_ptr_unpinned` if C does not keep it
   and does not call back."* `c.from_ptr_unpinned` exists for that documented
   case and is silent.
2. An `extern("c")` **declaration** with a parameter or return type that is, or
   contains, a managed reference (`*T`, `[]T`, `str`, `dyn`, a closure) →
   error. This makes spec §11.4 ("a pointer is never passed directly") enforced
   rather than advised, and fixes the contradicting `malloc`/`qsort` example in
   §11.3, which should use `c.ptr`. `std/os/libc.nest` already complies.
3. `transmute` of a managed reference to an integer → the same warning as 1.

The check needs only types: a `*T` is managed, a `c.ptr.<T>` is not, `Pin.<T>`
is the way across. No flow analysis.

## Decision 5: what the collector is written in

**Nest, with a small C (later: no) floor.** Feasible because:

- no-std programs already exist (`docs/.../no-std`), with `#lang("start")`,
  `#static`, raw `c.ptr` arithmetic, `transmute` and `#inline`;
- the collector never allocates through itself: its own metadata (pin table,
  mark stack, remembered set, block lists) lives in memory it gets from the OS
  page source and manages by hand through `c.ptr`;
- it must be compiled with **`-C gc=none`** — no shadow-stack frames, no write
  barriers, no `new`/`make` — and it must not call anything that allocates. A
  sema check enforces "no `new`/`make`/closures-that-capture in a package
  compiled with `gc=none` that claims `#lang("collector")`".

What stays in C (`nest_runtime.c`) for the first version: getting pages
(`mmap`/`VirtualAlloc`), `abort`, and the `setjmp` guard. Step 2 of the
overhaul moves the rest of the runtime into Nest anyway.

Bootstrapping is not an issue: the compiler is Rust, and the collector is just
a package (`packages/core/gc/` or `packages/std/rt/gc/`) compiled like `core`.
Risk: compiler bugs in the collector's own code are hard to debug — mitigated
by a C reference build of the same algorithm being **unnecessary** if the
collector has its own unit tests run against a fake heap (`core/rt/test.nest`
already runs tests with a test allocator).

Placement: `packages/core/gc/` (so no-std programs can opt into it as their
global allocator) with `std/rt/alloc.nest` claiming it by default.

## As implemented (1e)

- **Where.** `packages/core/gc/`: `collector.nest` (the `Collector`
  allocator, claiming `#lang("collector")`; the write barrier, claiming
  `#lang("gc_barrier")`; `gc_install`, `gc_heap_size`), `heap.nest` (blocks,
  size classes, large objects, sweep, free), `mark.nest` (roots and the
  descriptor walk), `table.nest` (an address hash table for the collector's
  own books), `floor.nest` (raw memory access and the floor).
- **Compiled frameless.** Every function declared in the directory of the
  `#lang("collector")` claim gets no shadow-stack frame and no write barrier
  (`FunctionAttrs::collector`, `lir::lower::mark_collector`), whatever the
  build's mode: `core` stays one precise library. Since nothing it allocated
  would be seen, the directory may not allocate: a `new`, a `make`, a
  closure that captures, a local a closure shares, or an address that
  outlives its frame there is a compile error
  (`sema::report_collector_allocations`). A collector built as its own
  `gc=none` library records `collector=true` and still links into precise
  programs.
- **The floor** is a `core.gc.Floor` of `*extern("c")` functions (pages, the
  shadow stack's head, the root tables, options, a failure report, a verify
  counter) the program installs with `gc_install` before its first
  allocation: `std`'s start sequence installs the runtime's `nest_gc_*`
  (`std/rt/alloc.nest`). So `core` declares nothing from a C library, and a
  `--no-std` program may use the collector by installing its own floor.
  The runtime's pages come straight from the OS: 1 MiB chunks, aligned to
  their size, from `mmap` / `VirtualAlloc`, carved into 32 KiB units (a
  bitmap per chunk); a request over half a chunk gets a mapping of its own.
  A chunk goes back when its last unit does, one empty chunk kept spare.
  `unpages` is told the size it gives back.
- **Heap.** A 16-byte header (descriptor, element count) before every
  payload. Small objects (≤ 8 KiB with the header) go in 32 KiB blocks of
  one size class (31 classes), with an object-start bitmap and a mark bitmap
  per block; larger ones (or alignment past 16) get their own block-aligned
  allocation. A hash table maps every block-aligned address to its owner, so
  any interior pointer finds its object.
- **Marking** walks the shadow stack (frame maps), the static root tables
  and the `gc_leak` set, then an explicit mark stack. A reference to no live
  object start — a dead memory root still pointing at what escape analysis
  freed — is ignored (the start bitmap says so).
- **Sweep** rebuilds the free lists, returns empty blocks and dead large
  objects. A collection runs when as much as survived the last one (8 MiB at
  least) has been allocated since, or on `gc_collect()`.
- **Free** returns a small cell to its free list or a large object to the OS;
  under `NEST_GC_POISON` the memory is filled with `0xDB` and never reused.
- **Cards.** One dirty flag per block (or large object), set by the barrier
  and at every allocation (no nursery yet, so first stores are unbarriered);
  cleared by the sweep. Nothing reads it until 1f.
- **Modes.** `NEST_GC_VERIFY` checks every root before each allocation and
  collection; `NEST_GC_STRESS=<n>` collects at every `n`th allocation.
  `just test-gc-stress` (`NEST_GC_STRESS=1 NEST_GC_VERIFY=1 cargo test -p
  nestc --lib`) runs every program the compiler's tests build under both:
  the programs inherit the variables, and the helpers drop the verification
  report from what a test reads. CI runs it on Linux.
- **Addresses handed to C are not roots** until 1g's `Pin`: `c.to_cstr`
  answers an address, so a second allocation before the call may collect
  the first string. `std` keeps such bytes in a slice until the call
  (`std/os/sys.nest`, `nul_terminated` / `cstr_at`); the stress run is what
  found `setenv`, `rename`, `getaddrinfo`, `exec` and `parse_f64` doing it.
  Escape analysis also moves a slice local to the heap when `&s[i]`
  escapes (the address is derived from `s` as far as `lir::promote` can
  tell), so such an address is read out of the slice instead.

## Implementation plan

Each sub-step is sized for one fresh agent (< ~150k tokens), ends green on
`cargo test -p nestc --lib`, and is committed on its own. 1a is this page plus
the Windows bridge (done).

| # | Sub-step | Touches |
|---|---|---|
| 1b | **Type descriptors and the typed allocation path.** *(done)* LIR emits a `Desc` constant per allocated/rooted type (incl. tagged-union form for enums, slice/dyn ref kinds); `New`/`Make` pass it; `Allocator.alloc` gains `desc`; `std/rt/alloc.nest`, the test allocator and the no-std docs' bump allocator updated. Boehm/NO_GC ignore it. Golden tests for descriptors. | `nestc/src/lir/` (new `gc_desc.rs`, `lower` of `New`/`Make`), `nestc/src/ir/layout.rs` (read only), `nestc/src/codegen/llvm/unit.rs` (emit globals), `packages/core/mem/alloc.nest`, `packages/std/rt/alloc.nest`, `packages/core/rt/test.nest`, `docs/.../no-std/allocator.md`, `spec/06` |
| 1c | **Shadow-stack lowering.** *(done)* `-C gc=precise\|none` option (in `common/options.rs`, recorded in `.nlib`, checked at link). Frame alloca, push/pop, register vs memory roots, per-safepoint `FrameMap` globals, store-before/reload-after; `nest_gc_top` global; `nest_guard_run` saves/restores it. Static root tables per package + `entry.rs` passes them to `nest_gc_init`. A debug runtime mode that walks the shadow stack at every safepoint and verifies every root points at an object start/inside the heap (Boehm still allocates). | `nestc/src/codegen/llvm/unit.rs` (+ a new `codegen/llvm/roots.rs`), `nestc/src/lir/safepoint.rs` (classify memory roots), `nestc/src/lir/entry.rs`, `nestc/src/common/options.rs`, `nestc/src/library/*` (setting in nlib), `nestc/runtime/nest_runtime.c` |
| 1d | **Write barrier + interior-pointer rules.** *(done)* Barrier on every heap store of a reference (card marking), elided for stores into freshly allocated objects before the next safepoint. Spec text: empty slices untraced; statics are roots (§2.x). | `codegen/llvm/unit.rs`, `lir/` (mark heap stores), `spec/02`, `spec/03`, `spec/06`, `docs/.../language/memory.md` |
| 1e | **The collector, in Nest (non-moving first).** *(done)* `packages/core/gc/`: page source (C shim `nest_gc_pages`), blocks, object-start bitmaps, size-class mature space, large-object space, mark-sweep using descriptors, shadow-stack + static + leak-set roots, `free`, poison mode. Claimed by `std/rt/alloc.nest`; Boehm removed from `build.rs`, `link.rs`, `justfile`, `nest_runtime.c`, `NEST_NO_GC` removed. `examples/gc/*` and `memory_nothing_reaches_is_collected` pass on Windows and Linux. | `packages/core/gc/*` (new), `packages/std/rt/alloc.nest`, `nestc/build.rs`, `nestc/src/codegen/link.rs`, `nestc/runtime/nest_runtime.c`, `justfile`, `examples/gc/*`, `nestc/src/codegen/llvm/tests.rs` |
| 1f | **Moving nursery.** Block nursery, inline bump fast path (codegen or `#inline` Nest), Cheney evacuation with forwarding headers and derived-pointer relocation, remembered set from 1d's cards, pinned blocks promoted in place, triggers/tuning env vars. Stress mode `NEST_GC_STRESS=1` (collect at every allocation) run over the codegen test corpus. | `packages/core/gc/*`, `nestc/src/codegen/llvm/unit.rs` (inline alloc), `nestc/src/codegen/llvm/tests.rs` |
| 1g | **`Pin` and the FFI lint.** `core/mem` `Pin.<T>`, `pin`, `new_pinned`, `make_pinned`, `c.from_ptr_unpinned`; `gc_pin` re-expressed; sema lint (warning) on `c.from_ptr` / `transmute` of managed refs, error on managed refs in `extern("c")` signatures; migrate `std`/`twig` call sites; spec §11 and §6.4.1, docs `c-ffi.md`/`memory.md`. | `packages/core/mem/*`, `packages/core/c` (`c.nest`), `nestc/src/sema/` (new lint), `packages/std/**`, `twig/src/**`, `spec/11-c-ffi.md`, `spec/06`, `docs/.../language/c-ffi.md`, `docs/.../language/memory.md` |
| 1h | **Performance pass.** `nogc` call-graph analysis to drop safepoints, back-edge polls, shared frame maps, benchmarks vs Boehm on Linux (Docker). Optional later: mature-space compaction; statepoints as a per-target alternative. | `nestc/src/lir/safepoint.rs`, `codegen/llvm/roots.rs` |

1g only depends on 1b (types) and can be done any time after it; the rest is a
chain.

## Decisions

- `Pin` lives in `core/mem` and is re-exported by `std`, because `core/c` and
  no-std programs need it.
- A managed reference in an `extern("c")` signature is an **error**; an
  unpinned managed pointer through `c.from_ptr` is a **warning**, silenced by
  `c.from_ptr_unpinned`.
- Empty slices lose pointer identity across a collection.
- The first version moves only the nursery; the mature space is non-moving
  mark-sweep, with compaction a later step.
