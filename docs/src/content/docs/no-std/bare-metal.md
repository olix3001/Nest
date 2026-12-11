---
title: A bare-metal program
description: A complete no-std program with its own entry point, panic handler and allocator, and how it is built and linked.
---

This page puts the pieces together: a program for a machine with no operating
system, which starts at its own entry point, reports a panic on a serial port,
and allocates from a buffer of its own. Everything here is built from `core`
alone.

:::caution
Bare-metal targets are where Nest *can* go, not where it has been tested. The
compiler's own tests run this shape of program on the host: its own entry point,
its own allocator and panic handler, linked without `std`'s runtime. Running on
a board also needs a cross toolchain and a linker script, which are the board's.
:::

## The package

```toml
[package]
name = "blink"
version = "0.1.0"
no-std = true

[[bin]]
name = "blink"
path = "src/main.nest"

[build]
# The board's memory map, and the linker for its architecture.
linker = "aarch64-none-elf-gcc"
link-args = ["-T", "board.ld"]
nestc-args = ["--target", "aarch64-unknown-none", "-C", "os=none"]
```

`no-std = true` builds the package on `core` alone and links it without `std`'s
runtime or the collector. `[build]` is how the root package adds to its own
compile and link commands; `-C os=none` makes `#when(os = .Bare)` true, and
`core.target.OS` is `Os.Bare`.

## The program

```nest
{ Allocator, Desc, make, transmute } :: import <core/mem>
{ Location } :: import <core/loc>
{ trap } :: import <core/fail>

// ===< Output >===

// The serial port's transmit register, on this board.
UART: usize :: 0x09000000

// One byte out. There is no volatile store in Nest yet, so nothing but the
// store itself keeps this write in the program.
put_byte :: func (b: u8) -> void {
    const tx: *mut u8 := transmute.<*mut u8>(UART)
    tx.* = b
}

put :: func (s: str) -> void {
    for b in s.as_bytes() { put_byte(b) }
}

// ===< Failing >===

// `core` declares the panic handler; without `std`, the program writes it.
halt :: #lang("panic_handler") func (msg: str, loc: Location) -> never {
    put("panic: ")
    put(msg)
    put("\n")
    loop {}
}

// ===< Memory >===

SIZE: usize :: 65536

#static ARENA: [SIZE]u8 := .{ 0; SIZE }

Bump :: struct { next: usize, end: usize }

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

// ===< Starting >===

// The first code to run: the linker script points the reset vector here.
_start :: #lang("start") extern("c") func () -> never {
    const base: usize := transmute.<usize>(&ARENA[0])
    HEAP.next = base
    HEAP.end = base + SIZE

    let squares: []mut u32 := make.<[]u32>(8)
    for i in 0..<8 { squares[i] = cast.<u32>(i * i) }
    put("ready\n")
    loop {}
}
```

## What the compiler checks

Built with `--no-std`, the program must answer what `core` leaves open, and the
compiler says so when it does not:

- no `#lang("panic_handler")`: *nothing implements `#lang("panic_handler")`,
  which `core` declares*;
- an allocation with no `#lang("global_allocator")`: the error points at it;
- a claim of the wrong shape — a handler with another signature, an allocator
  that is not a `#static` or whose type does not implement `Allocator`, a
  `#lang("start")` that is not `extern("c")`;
- any `import <std/...>`.

## What is linked

Because the program claims `#lang("start")` itself, the compiler generates no
`main`, and the program is linked with no C startup and no C library. What goes
in besides the program's own objects and `core`'s:

- **the builtins** (`libnest_builtins.a`): `f128` arithmetic and formatting in
  software, for targets whose hardware has no binary128;
- **`memcpy`, `memset`, `memmove`, `memcmp`** (`libnest_mem.a`): the backend
  lowers large copies and fills to these calls, as C compilers do;
- `libgcc`, for 128-bit integer division the builtins use (clang's builtins
  library on Windows, where `libnest_mem.a` also supplies the `_fltused` and
  `__chkstk` the C runtime otherwise would).

None of them needs an operating system. `std`'s runtime (`libnest_runtime.a`)
is not linked, and the collector only if the program claims it.

## What is missing

- **The stack check** is off: it compares each recursive call's frame with a
  limit `std`'s runtime reads from the operating system, and without `std` the
  limit stays zero.
- **Program arguments and the environment** are `std`'s. The entry point takes
  whatever the platform passes, in whatever registers it passes them.
- **A panic does not unwind** anywhere; with no handler to return to, `halt`
  above loops.
- **Volatile access** does not exist yet, so a store to a memory-mapped
  register is an ordinary store.
