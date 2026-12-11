---
title: The global allocator
description: The Allocator trait, claiming a global allocator, and a bump allocator for a no-std program.
---

Every allocation in a Nest program — `new.<T>()`, `make.<[]T>(n)`, and an
address the compiler moves to the heap because it outlives its frame — calls
**the global allocator**: the one `#static` value a program marks
`#lang("global_allocator")`. Its type implements `core.mem.Allocator`.

## The trait

```nest
Allocator :: #lang("allocator") trait {
    // `size` bytes aligned to `align`, zeroed, for an object `desc` describes.
    alloc :: func (self: *Self, desc: *Desc, size: usize, align: usize) -> *mut u8
    // Give back what `alloc` returned. A hint an allocator may ignore.
    free :: func (self: *Self, p: *mut u8) -> void
    // `gc_collect()`: reclaim what is unreachable, if this allocator can tell.
    collect :: func (self: *Self) -> void
    // `gc_leak(p)`: keep `p` alive until `free(p)`, whatever reaches it.
    leak :: func (self: *Self, p: *mut u8) -> void
    // `gc_pin(p)` / a `Pin`: one more pin on the object `p` points into.
    pin :: func (self: *Self, p: *u8) -> void {}
    // One pin fewer on the object `p` points into.
    unpin :: func (self: *Self, p: *u8) -> void {}
}
```

The first four are required; `pin` and `unpin` are optional and do nothing
unless an impl defines them. The memory `alloc` returns must be **zeroed**:
`new` and `make` promise zeroed values and do not clear them again. `alloc`
must not return without memory; an allocator that runs out fails the program
itself (with `trap()`, or a panic).

`desc` is the allocated type's **descriptor**, a read-only table the compiler
emits once per type it allocates: `Desc { size, flags, n }` (`core.mem.Desc`)
followed by `n` entries saying which words of the object are references. A
`make.<[]T>(n)` passes `T`'s descriptor with bit 0 of `flags` set, and `size`
is then one element's. A collector traces objects with it; an allocator that
does not trace (a bump pointer, an arena) ignores it.

A program built with `--no-std` defaults to `-C gc=none`: there is no
collector unless it brings one, so the compiled code keeps no books for one.
A program whose allocator is a precise collector opts in with
`-C gc=precise`, and the compiled code then keeps that collector's books: a
shadow-stack frame in every function that holds a reference across a call, a
table of the statics that hold references, and a write barrier
(`_NEbarrier`, a no-op the compiler defines for now) after every store of a
reference into memory that may be in the heap. Every library such a program
links must be built with `gc=precise` too. Libraries keep the books by
default even with `--no-std` (a collecting program may link them); a
`gc=none` program may still link one, and only pays for the books it does
not use.

`free` is what the compiler's escape analysis calls when it can prove an
allocation is no longer reachable, and what `drop(p)` calls. The collector
intrinsics in `<core/gc>` call `collect`, `leak` and `pin`, and releasing a
`Pin` (`<core/mem>`) calls `unpin`. A pinned object must stay alive and must not
move until its last pin is taken off or `free` releases it. An allocator that
does not reuse memory implements `free`, `collect` and `leak` as nothing, and
leaves out `pin` and `unpin`, since nothing it hands out moves or goes away.

## Claiming one

`#lang("global_allocator")` goes on a `#static`: every allocation is handed its
address as `self`.

```nest
#lang("global_allocator")
#static HEAP: Bump := Bump { next: 0, end: 0 }
```

The compiler checks that the claim is a `#static` and that its type implements
`Allocator`. Claims are ranked like every `#lang` item: `std`'s (the precise
collector, `core.gc.Collector`) is a default, and a program built with `std`
may claim its own instead.

A `--no-std` program can use the collector itself: claim a `#static` of
`core.gc.Collector` and, before anything allocates, install its **floor** —
the C functions it gets pages, its options and the program's roots from —
with `core.gc.gc_install(Floor { ... })` (`std/rt/alloc.nest` is the
example). Build it with `-C gc=precise`, so the program keeps the shadow
stack the collector walks.

## A bump allocator

The simplest allocator hands out the next free bytes of a buffer and never takes
any back. This one serves a program built with `--no-std` from a static buffer:

```nest
{ Allocator, Desc, make, transmute } :: import <core/mem>
{ Location } :: import <core/loc>
{ trap } :: import <core/fail>

// Without `std`, the panic handler is the program's too.
halt :: #lang("panic_handler") func (msg: str, loc: Location) -> never {
    trap()
}

SIZE: usize :: 4096

// The memory handed out. Zero already, which is what `alloc` promises.
#static ARENA: [SIZE]u8 := .{ 0; SIZE }

Bump :: struct {
    next: usize,
    end: usize,
}

impl Allocator for Bump {
    alloc :: func (self: *Self, desc: *Desc, size: usize, align: usize) -> *mut u8 {
        const start: usize := (HEAP.next + align - 1) / align * align
        if start + size > HEAP.end { trap() }
        HEAP.next = start + size
        return transmute.<*mut u8>(start)
    }

    free :: func (self: *Self, p: *mut u8) -> void {}
    collect :: func (self: *Self) -> void {}
    leak :: func (self: *Self, p: *mut u8) -> void {}
}

#lang("global_allocator")
#static HEAP: Bump := Bump { next: 0, end: 0 }

main :: func () -> i32 {
    const base: usize := transmute.<usize>(&ARENA[0])
    HEAP.next = base
    HEAP.end = base + SIZE

    let xs: []mut i32 := make.<[]i32>(10)   // from ARENA
    xs[9] = 27
    return xs[9] - 27
}
```

`alloc` updates `HEAP` directly rather than through `self`: the trait takes
`self: *Self`, and a program writes its own static by name.

The buffer is a `#static`, not a local in `main`. Storing the address of a local
in a static is an address that outlives its frame, so the compiler would move
the local to the heap — through the allocator that is not set up yet.

The compiler's own test of this is `nestc/src/testdata/no_std/bump.nest`.

## Without an allocator

A program built without `std` that claims no allocator may still build, as long
as its own code never allocates. `core` allocates only where a program asks it
to — formatting into a `Buf`, for example — and if such code runs anyway, the
allocation stops the program with a trap. An allocation the program writes
itself is a compile-time error instead:

```
error: this allocates, and the program has no global allocator: built with
`--no-std`, so nothing is: claim one with `#lang("global_allocator")` on a
`#static` whose type implements `core.mem.Allocator`
```
