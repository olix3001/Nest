---
title: Programs without std
description: What core is, what std's runtime adds, and what a no-std program supplies itself.
---

Every Nest program is built on `core`. Most are also built on `std`, and get
three things from it without importing anything: a **panic handler** that
prints a report, a **global allocator** backed by a garbage collector, and a
**start sequence** that initializes the runtime and keeps the program's
arguments. A program built **without `std`** has none of these, and supplies
the ones it needs itself. That is what makes it possible to run a Nest program
where there is no operating system at all.

## `core` and `std`

`core` holds the language's mechanisms and nothing that needs a C library or an
operating system: the types, the traits the operators and loops are wired to,
`Option` and `Result`, formatting into a buffer (floats included, written in
Nest), iterators, slices. It never imports `std`, and the compiler refuses a
`core` that tries.

What `core` cannot decide it **declares**, as a hook a program answers
(see [Language items](#language-items-hooks-and-who-wins) below):

| `core` declares | `std` answers with | Without `std` |
|---|---|---|
| `#lang("panic_handler")` — what a panic does | a report on stderr, then `abort` | required: the build fails without one |
| `#lang("global_allocator")` — where `new`, `make` and promoted addresses get memory | the precise collector (`core/gc`) | required only if the program allocates |
| `#lang("start")` — how the process starts | initializes the runtime, keeps `argv`, calls `main` | optional: see [Entry points](#entry-points) |
| `#lang("test_runner")` — how a test binary runs | reports each test, survives failures, filters | `core`'s: runs every test silently |

## Building without `std`

In a package, say so in `nest.toml`:

```toml
[package]
name = "firmware"
version = "0.1.0"
no-std = true
```

twig then passes `nestc --no-std`, and does not build or hand over `std` at all.
With `nestc` directly, pass `--no-std` yourself. Either way:

- any `import <std/...>` is an error;
- the program is linked **without** `std`'s runtime and the collector, and
  defaults to `-C gc=none` (no shadow stack, root tables or write barriers;
  `-C gc=precise` opts back in for a program that brings a precise collector);
- the program must claim `#lang("panic_handler")`, and a global allocator if it
  allocates.

The smallest program built this way:

```nest
{ Location } :: import <core/loc>
{ trap } :: import <core/fail>

halt :: #lang("panic_handler") func (msg: str, loc: Location) -> never {
    trap()
}

main :: func () -> i32 {
    return 0
}
```

`trap()` is the machine's own trap instruction, and no library is needed for
it.

## Allocation

`new.<T>()`, `make.<[]T>(n)` and an address that outlives its frame (which the
compiler moves to the heap) all allocate from the one value the program marks
`#lang("global_allocator")`. Without `std` there is none until the program
claims one, and a program that allocates without one does not build: the error
points at the first `new`, `make` or promoted address in the program's own
code. A program that never allocates needs no allocator.
[The global allocator](allocator/) says how to write one.

## Entry points

A program with a `main` is started the ordinary way: the compiler generates a C
`main` that calls `main` (through `std`'s start sequence when there is one), and
the C library's startup calls that. Without `std` this still links the C
library's startup, which needs a C library.

A program that claims `#lang("start")` **itself** is started there instead: the
compiler generates no entry point, and the claiming function is the first code
to run. It is the operating system's or the hardware's to call, so it must be
`extern("c")`:

```nest
_start :: #lang("start") extern("c") func () -> never {
    // ...
}
```

Without `std`, such a program is linked with **no C library and no C startup**
(`-nostdlib -static`), only with what generated code itself needs: the
builtins (`f128` in software) and `memcpy`, `memset`, `memmove` and `memcmp`,
which a compiler lowers some copies to. On macOS, where every executable links
`libSystem`, only the entry point changes. On Windows the program is a console
program whose image entry is the claiming function, linked with no C runtime;
returning from it ends the process with that status.

A program *with* `std` may claim `#lang("start")` too; it then starts before
`std`'s runtime is initialized, and should call `std`'s start sequence
(`std/os/sys.nest`) itself.

## Language items, hooks, and who wins

A `#lang` tag is claimed by at most one declaration, with one exception: claims
are ranked **`core` < `std` < everything else**, and a higher claim replaces a
lower one without a diagnostic. So `std`'s panic handler, allocator and start
sequence are defaults: a program built with `std` may still answer any of them
over, and two claims at the same rank are still a duplicate.

A `#lang` function **with no body** is a hook: a declaration, in a package
compiled before the program exists, of a function some other package supplies.
`core`'s panic handler is one:

```nest
@public panic_handler :: #lang("panic_handler") func (msg: str, loc: Location) -> never
```

Calls to it link to whichever function claims the same tag with a body, which
must have the same signature. A program build that leaves a hook unanswered is
an error, naming the package that declared it.

## Tests

`twig test` works in a `no-std` package. The test binary uses `core`'s runner,
which runs every test in order with no output; a failing test goes to the
program's panic handler, so what happens next is the handler's decision.
`core`'s own tests build this way.
