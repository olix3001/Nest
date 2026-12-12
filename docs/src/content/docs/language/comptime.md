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

- a range with constant bounds: `0..<4`, `1..=N` where `N :: 3`, or bounds that
  depend on types (see [Looping by type](#looping-by-type));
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
that do not exist (unless the condition asks about types, see
[Choosing by type](#choosing-by-type)):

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

A run-time variable is an error in any `comptime` form.

## Choosing by type

A `comptime if` or `comptime match` can also ask about types and call `#const`
functions: `size_of`, `align_of`, `type_id`, `type_info.<T>()` and its fields, a
member's `m.offset` and `m.size`, and `const` generic parameters. Inside a
generic function the choice is made separately for every type it is used with:

```nest
{ size_of } :: import <core/mem>

describe :: func <T> () -> str {
  return comptime if size_of.<T>() <= 8 { "fits in a register" } else { "passed in memory" }
}

plural :: func <const N: usize> () -> str {
  return comptime match N {
    0 => "no items",
    1 => "one item",
    _ => "several items",
  }
}
```

`describe.<u32>()` contains only the first branch and `describe.<[4]u64>()` only
the second. This works for generic functions from other packages too.

Because the choice waits until types are known, every branch is type-checked
once, for any `T`: each branch has to make sense for every type, the way both
branches of an ordinary `if` do. The function also has to return on every path,
as with an ordinary `if`. A `comptime match` like this does not need a `_` arm,
but using it with a value that no arm matches is an error.

## Looping by type

A `comptime for` range or array can ask about types too: a `const` generic
parameter, `size_of.<T>()`, `type_info.<T>().size`, a member's `m.offset` or
`m.size`, or a `#const` function. Inside a generic function the loop is unrolled
separately for every instantiation:

```nest
{ size_of } :: import <core/mem>

fill :: func <const N: usize> () -> usize {
  let mut total: usize := 0
  comptime for i in 0..<N {
    // `i` is a constant in each copy: an array length, a generic argument,
    // or the condition of another `comptime` form.
    comptime if i == 0 { total = total + 100 }
    let row: [i]u8 := .{ 1; i }
    total = total + row.len()
  }
  return total
}

count_bytes :: func <T> () -> usize {
  let mut n: usize := 0
  comptime for _ in 0..<size_of.<T>() { n = n + 1 }
  return n
}
```

`fill.<3>()` contains three copies of the body, with `i` equal to `0`, `1` and
`2`; `count_bytes.<u32>()` contains four. This works for generic functions from
other packages too.

The body is type-checked once, for every value of the loop variable, the way a
generic function is checked once for every `T`. So the variable has to be an
integer, `bool`, `char` or a member or variant description, the sequence's type has to be known where the loop is
written (write an array literal's type: `[2]usize { A, B }`), and a local `::`
constant or function inside the body cannot use the variable.

## Looping over the members of a generic type

`type_info.<T>().members` and `.variants` can be looped over when `T` is a
generic parameter. Each instantiation gets one copy of the body per member of
the type it is used with, and `v.[m]` is that member, at its own type:

```nest
{ type_info } :: import <core/reflect>

sum_ints :: func <T> (v: T) -> i64 {
  let mut total: i64 := 0
  comptime for m in type_info.<T>().members {
    comptime match m.kind {
      .Int | .Uint => { total = total + v.[m] },
      _ => {},
    }
  }
  return total
}

equal :: func <T> (a: T, b: T) -> bool {
  comptime for m in type_info.<T>().members {
    if a.[m] != b.[m] { return false }
  }
  return true
}
```

`sum_ints(Point { x: 1, y: 2, visible: true })` adds `x` and `y` and skips
`visible`; `equal` compares two values member by member, with each member's own
`==`. This works for generic functions from other packages too.

In each copy, `v.[m]` works the way the member itself would:

- operators: `v.[m] + 1`, `-v.[m]`, `!v.[m]`, `a.[m] == b.[m]`,
  `a.[m] < b.[m]`. On a struct member they call its `Add`, `Eq` or `Ord`
  impl. The two sides may be members of two loops: `a.[m] * b.[n]`;
- `cast.<i64>(v.[m])`;
- its own fields, as deep as they go: `v.[m].x`, `v.[m].pos.y`, and writing
  them through a pointer: `p.[m].x = 0`;
- its methods, its type's own or a trait's: `v.[m].len()`,
  `p.[m].bump(3)`. A number literal passed to one takes the parameter's type;
- passing it to a generic function, whose parameter type becomes the member's
  type: `describe(v.[m])` with `describe :: func <U> (x: U)` can ask
  `type_info.<U>()` about it;
- using it where a known type is wanted, or putting a value of a known type
  into it: `total = total + v.[m]` with `total: i64` works for any integer
  member that fits in an `i64`;
- writing it: `p.[m] = p.[m] * 2` through a pointer `p: *mut T`.

`m` itself is a constant in each copy, so `m.name`, `m.offset` and `m.size` can
be used in a `comptime if`, in a `comptime match` and at run time.

The body is still checked only once, before the member types are known, so some
things have to wait: what does not fit a member is reported for the type the
function is used with, pointing at the line in the loop. A copy whose member is
a `bool` cannot add `1` to it, a `str` member cannot be cast to a number, and a
member without the trait a method or a generic needs is an error there. Use
`comptime if` or `comptime match` on `m` to keep such lines out of the copies
they do not fit. A member cannot be indexed (`v.[m][0]`) inside such a loop,
and a method called on it cannot take generic arguments or be generic itself.
