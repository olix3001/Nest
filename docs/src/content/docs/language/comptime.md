---
title: Compile-time code
description: comptime for, comptime if, comptime match, and typed member access with v.[m].
---

Writing `comptime` in front of a `for`, an `if` or a `match` runs it while the
program is compiled. The compiler decides which code exists, and only that code
is checked and compiled.

## `comptime for`

A `comptime for` is unrolled: the body is repeated once per value, and each copy
is type-checked on its own.

```nest
io :: import <std/io>

SIZES :: ([3]usize { 1, 2, 4 })

main :: func () {
  comptime for n in SIZES {
    // `n` is a constant in each copy, so it can be an array length.
    let buf: [n]u8 := .{ 0; n }
    io.println(f"{buf.len()}")
  }
}
```

It iterates:

- a range with constant bounds: `0..<4`, `1..=N` where `N :: 3`;
- an array constant or an array literal;
- the members or variants of a struct or enum, through `type_info`:

```nest
io :: import <std/io>
{ type_info } :: import <core/reflect>

Config :: struct { port: u16, verbose: bool, name: str }

main :: func () {
  comptime for m in type_info.<Config>().members {
    io.println(m.name)   // port, verbose, name
  }
}
```

The loop variable is a constant in each copy. A number, `bool`, `char` or string
can be an array length or a generic argument; a member or variant is a
description you can read anywhere a constant goes, including its layout:

```nest
io :: import <std/io>
{ type_info } :: import <core/reflect>

Header :: struct { tag: u8, len: u32, flags: u16 }

main :: func () {
  comptime for m in type_info.<Header>().members {
    AT :: m.offset            // 0, then 4, then 8
    io.println(f"{m.name} at {AT}, {m.size} bytes")
  }
}
```

A description is compile-time data, at the top level as well:
`LEN_AT :: type_info.<Header>().members[1].offset` is the constant `4`.

`break` and `continue` inside the body belong to the enclosing run-time loop,
if there is one.

## Typed member access: `v.[m]`

Inside a loop over `type_info.<T>().members`, `v.[m]` is the member `m` of `v`,
as if its name had been written. Each copy of the body sees the member at its
own type:

```nest
{ type_info } :: import <core/reflect>

Stats :: struct { hits: u32, misses: u32, bytes: u64 }

total :: func (s: Stats) -> u64 {
  let mut sum: u64 := 0
  comptime for m in type_info.<Stats>().members {
    sum = sum + cast.<u64>(s.[m])   // s.hits, then s.misses, then s.bytes
  }
  return sum
}
```

The members of a tuple struct are reached the same way: `v.[m]` is `v.0`,
`v.1`, …

## `comptime if`

The condition is evaluated while compiling and must be a `bool`. Only the chosen
branch is compiled; the other one is never checked, so it may use names or types
that do not exist:

```nest
DEBUG :: false

log :: func (msg: str) {
  comptime if DEBUG {
    debug_sink.write(msg)   // never checked while DEBUG is false
  }
}
```

An `else if` after a `comptime if` is compile-time too. Like `if`, it is an
expression:

```nest
WIDTH :: 64
let mask: u64 := comptime if WIDTH == 64 { 0xffff_ffff_ffff_ffff } else { 0xffff_ffff }
```

Inside a member loop, `comptime if` picks code per member:

```nest
comptime for m in type_info.<Config>().members {
  comptime if m.name == "name" {
    io.println(c.[m])
  } else {
    io.println(f"{m.name} is not text")
  }
}
```

## `comptime match`

Chooses the first arm that matches, while compiling. An arm is a literal, a
variant without a payload (`.fast`), `_`, a name (bound to the value as a
constant), or several of those joined with `|`. A value that no arm matches is a
compile error. The arms that are not chosen are never checked.

```nest
Mode :: enum { fast, small }
MODE: Mode :: .fast

comptime match MODE {
  .fast => { unroll_everything() },
  .small => { keep_it_compact() },
}
```

## Choosing by target

`OS`, `ARCH` and `PROFILE` from `<core/target>` are constants, so any
`comptime` form can choose by the target being built. Only the matching code is
compiled, so the other arms may call functions that exist only elsewhere:

```nest
{ OS } :: import <core/target>

page_size :: func () -> usize {
  return comptime match OS {
    .Windows => windows_page_size(),
    .Linux | .Macos => posix_page_size(),
    _ => 4096,
  }
}
```

`ARCH` is one of `.X86_64`, `.Aarch64`, …, and `PROFILE` is `.Debug` or
`.Release`.

## What the compiler can read

Conditions, ranges and arrays are evaluated from literals, constants (`::`) —
your own, a library's, and the target constants above — the variables of
enclosing `comptime for` loops, arithmetic, comparisons, `&&` / `||` / `!`,
indexing into an array constant, `.len()` of a string or array, variants without
a payload, and the `.name` and `.index` of a member or variant.

A `comptime` form decides which code exists before that code is type-checked,
so it cannot use anything that needs types: a function call (`size_of`, a
`#const` function) or a member's layout (`m.offset`, `m.size`, `m.attrs`). Those
are errors at the `comptime` form, and constants everywhere else — read them in
a `::` constant or in ordinary code. A run-time variable is an error too.

A generic parameter has no value until its function is called with a concrete
type, so `comptime for m in type_info.<T>().members` with a generic `T` is not
supported yet.
