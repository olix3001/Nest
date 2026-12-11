# 03 — Types

A type is a compile-time value. Anywhere a type is expected, any `::`-bound name
whose value is a type may be used, as may the type-forming syntax below. Types
are first-class at compile time: they can be passed to generic functions, stored
in `::` constants, and inspected by reflection (planned; see
[12-reflection.md](12-reflection.md)).

## 3.1 Primitive types

```
Signed integers:   i8  i16  i32  i64   iN    (arbitrary width N in 2..=65535; i1 is not a type)
Unsigned integers: u8  u16  u32  u64   uN    (arbitrary width N in 1..=65535; u1 is bool)
Pointer-sized:     isize usize                (signed / unsigned integer wide enough to hold any address or index)
Floating point:    f16  f32  f64  f128        (exactly these widths; there is no bare `float`)
Boolean:           bool   (an alias for u1)
Text:              char   (Unicode scalar, 32-bit)   str      (UTF-8, borrowed — see below)
Unit:              void   (the empty tuple; a function with no `-> T` returns void)
Uninhabited:       never  (the type of an expression that does not return)
Sizeless:          opaque (a pointee this program does not describe — see below)
```

Integers are **two generic families**, and `i32` and friends are sugar for them:

```
int.<N>             N: u16     a signed integer N bits wide
uint.<N>            N: u16     an unsigned one
i32   == int.<32>
u8    == uint.<8>
```

`i8`/`i16`/`i32`/`i64` and `u8`/`u16`/`u32`/`u64` are the familiar cases, so `u7`,
`i24` and `u4096` are equally legal — a width `N` up to `65535`. `i1` is **not** a
type; `u1` is spelled `bool`, and `uint.<1>` is the same type as `bool` rather
than a second one-bit integer. Floats exist only at the widths
`f16`/`f32`/`f64`/`f128`: the IEEE-754 binary formats. There is no x87 80-bit
float — it exists on one architecture only — and `f128` is the same type on every
target: where the machine has no quad-precision arithmetic, the runtime supplies
it in software.

A width is a `u16` because `65535` is the largest legal one, and it is always a
compile-time number: any constant that fits converts into one implicitly, and one
that does not is an error where it is written.

Signedness is **not** an argument. It selects which family a type belongs to,
which is why there are two constructors rather than one `int.<N, S>`: nothing is
ever generic over signedness, so an argument for it would buy an inference
variable no program could solve, and would let a signed type and an unsigned one
unify through it.

#### `MIN` and `MAX`

Every width has extremes, `Self.MIN` and `Self.MAX`, declared as ordinary
associated constants on the family impls — not compiler-known values:

```nest
impl <const N: u16> int.<N> {
  MAX :: cast.<Self>(~cast.<uint.<N>>(0) / 2)
  MIN :: cast.<Self>(~cast.<uint.<N>>(0) / 2 + 1)
}

impl <const N: u16> uint.<N> {
  MIN :: cast.<Self>(0)
  MAX :: cast.<Self>(~cast.<Self>(0))
}
```

Both are computed in the **unsigned** family of the same width, the only place
every intermediate value fits: `~cast.<uint.<N>>(0)` is every bit of the width
set, half of that is the signed ceiling, and one past it — wrapping — is the
signed floor. The final `cast` is explicit and reduces modulo `2^N`, which is
what lands `MIN` on the sign bit. They are **not** written as `2^(N-1)`: a
shift's operands are linked to one width (§6.6), so `1 << N` has no type wide
enough to hold it without overflowing on the way. Because `N` is in scope in
the impl, `i8.MAX` and `i32.MAX` are the same declaration evaluated at
different widths.

The families exist so that the operations on integers can be **written once**.
`wrapping_add` is not compiler syntax; it is an inherent method in `core`, on an
`impl` over a whole family, exactly as `.len()` is an inherent method on
`impl <T> []T`:

```nest
impl <const N: u16> int.<N> {
  wrapping_add :: #intrinsic func (self: Self, rhs: Self) -> Self
}
```

Per-width impls could not do this: `u4096` is a legal type, so there is no finite
list to write out. `Self` inside such an impl is the family member being
implemented, which is what lets the signature say *same family, same width, no
widening* without stating a bound.

`i32` and `int.<32>` are **the same type**, not two types that convert. The short
spelling is the ordinary one, and the generic form appears where a width has to be
spoken about — an `impl` header, a bound, a reflection query.

#### Widening

A **narrower integer may stand where a wider one is wanted**, because no value is
lost doing it. The reverse may not, because most values would be:

```nest
f :: func (n: u32) -> u32 { return n }
g :: func (x: u16) -> u32 { return f(x) }   // fine
h :: func (x: u32) -> u16 { return x }      // error
```

The rule is range containment, not "more bits", so the signed cases fall out of it
rather than being special-cased:

| from → to | |
|---|---|
| same signedness, wider | `u8` → `u32`, `i8` → `i64` — always |
| unsigned → signed | only when **strictly** wider: `u8` → `i16` yes, `u8` → `i8` no |
| signed → unsigned | never, at any width |

A widening is exact, so it is a conversion the compiler inserts rather than one
the program writes. A narrowing stays written down, as `cast`, because the program
should say which values it meant to lose.

A `const` generic parameter fills a slot on the same rule: a `<const N: u16>` is a
good `u32` argument for the same reason a `u16` value is.

#### Pointer-sized integers

`isize` and `usize` are **not** compiler primitives, and not members of either
family. They are declared in `core` as `distinct` types over the integer as wide
as a pointer:

```nest
usize :: distinct uint.<PTR_BITS>
isize :: distinct  int.<PTR_BITS>
```

`PTR_BITS` is a compile-time constant the build supplies, from `core/target` —
a module the compiler generates, alongside `OS`, `ARCH` and `PROFILE`. Those
three are values of `Os` / `Arch` / `Profile`, enums declared in `core/os`, so a
program branches on them exhaustively rather than comparing strings:

```nest
{ OS } :: import <core/target>
{ Os } :: import <core/os>

newline :: func () -> str {
  return OS.match { .Windows => "\r\n", _ => "\n" }
}
``` Being `distinct` is what does the work: `usize` and
`u64` have the same representation on a 64-bit machine and are still different
types, so `impl usize` and `impl u64` cannot collide and a count of bytes cannot
be handed to something that wanted a number of them.

Being `distinct` also means they **inherit** the families' methods with `Self`
rebound to the pointer-sized type (§2.4), so `n.wrapping_add(m)` on a `usize` is
a `usize` and needs no impl of its own.

They take no part in widening, in either direction. Whether a `u64` fits a `usize`
is the target's business, and a conversion that appeared on one machine and not
another would be worse than one that never happens — so crossing into or out of a
pointer-sized type is written down. Use `isize`/`usize` for addresses, lengths and
indices (`.len()`, indexing, C interop sizes), and a fixed width otherwise.

`str` is **not** a compiler primitive. It is declared in `core` as
`#lang("str") distinct []u8` — a byte slice with a UTF-8 invariant, which is the
same thing Rust's `str` is. Being `distinct` rather than a plain `[]u8` gives the
invariant somewhere to live, gives slicing a place to check character boundaries,
and lets text operations hang off something that is not every byte slice; being
`distinct` rather than a primitive means it inherits all the slice machinery —
interior pointers, bounds, GC tracing — rather than reimplementing it. A string
literal has type `str`, and `s.len()` is its length in **bytes**.

The **owned**, growable string lives in `std`, built on top of `str` and tagged
`#lang` so that a `str` coerces into it implicitly. The same split applies to
vectors, which `std` builds on slices.

### `never`

`never` is the type of an expression that **does not produce a value because
control never reaches past it**. `return`, `break`, `continue` and a `loop` with
no `break` all have type `never`, and so does a call to a function declared
`-> never`:

```nest
abort :: func () -> never
panic :: func (msg: str) -> never
```

`never` has **no values**. That is what makes its one rule sound:

> `never` converts implicitly to **every** type. No type converts to `never`.

The conversion can never actually run — reaching it would mean holding a value of
an uninhabited type — so it costs nothing and is safe in every position. It is
what lets a diverging call sit wherever a value is expected, with no special case
in the type checker:

```nest
classify :: func (n: i32) -> str {
  return n.match {
    0     => "zero",
    1..=9 => "small",
    _     => panic("out of range"),   // never, converted to str
  }
}

let x := if ok { compute() } else { abort() }
```

The rule is **one-way**. `let x: never := 5` is an error: `never` is uninhabited,
so no value has that type. Were the conversion symmetric, that binding would
type-check and then convert `x` into anything at all.

A function declared `-> never` is **checked to genuinely never return**. A body
with a reachable path to its end, or a reachable `return`, is an error — a
`-> never` that can return would make the conversion above a lie. A body
satisfies the rule by ending in a call to another `-> never` function, a `loop`
with no `break`, or a `match` all of whose arms diverge.

`never` is not `void`. `void` is the unit type: it has exactly one value, and a
function returning it *does* return. `never` has zero values and its functions do
not return at all.

### `opaque`

`opaque` is a type with **no size and no values**. It exists for the foreign
cases where the pointee is not ours to describe: C's `FILE`, a `sqlite3`, any
handle a library hands back without publishing the struct behind it.

> `opaque` is a type only **behind a pointer**. `*opaque` and `*mut opaque` are
> ordinary types; a bare `opaque` in any position that needs a size — a
> variable, a field, a parameter, an array or slice element, a generic argument
> to `new` or `size_of` — is an error.

This is the same rule `dyn Trait` obeys (§3.4) and it holds for the same reason:
a type with no size has no values, so there is nothing a value position could
hold. It is enforced on the spelling, where the message can point at what was
written, and again on the laid-out type, so that an alias (`A :: opaque`) or a
generic argument cannot smuggle one into a value position.

Conversions are **explicit in both directions**:

```
p := cast.<*opaque>(q)      // *T   -> *opaque
q := cast.<*T>(p)           // *opaque -> *T
```

There is no implicit conversion into or out of `*opaque`. The one implicit move
is the ordinary mutability one that every pointer has, `*mut opaque` ->
`*opaque` (§3.2). Reading through a `*opaque` is an error: there is no value to
load, which is the whole of what the type says.

`opaque` is **one built-in type**, not a declaration form. A library that wants
a nominal handle — so that its pointer does not interchange with every other
`*opaque` — writes:

```
Sqlite :: distinct opaque
```

`distinct` (§3.7) already mints a fresh nominal type, and a `distinct` standing
over `opaque` does not hold one, it *is* one with a name of its own: the
declaration is legal, `*Sqlite` is a type, and `Sqlite` by value is refused
exactly as `opaque` is. `std/c` spells it `c.void`, which is the name a C
programmer looks for; it is an alias, so it is the same type and obeys the same
rules (§11).

Integer literals have type `comptime_int` and float literals `comptime_float`
until context assigns a concrete type (see
[01-lexical-structure.md](01-lexical-structure.md)); a `comptime_int` implicitly
converts to any integer type whose range holds its value. Between concrete
numeric types there are **no implicit conversions**; widening and narrowing both
go through `cast`.

### Integer overflow

What a **run-time** integer operation does when its result does not fit is a
property of the **build**, not of the program:

| Setting | Behaviour |
|---|---|
| `overflow=trap` (default) | the program panics |
| `overflow=wrap` | the result wraps, two's complement |

The build tool chooses; the compiler is handed the answer. A program that wants
one specific behaviour regardless says so in the source, with `wrapping_add`,
`checked_add`, `saturating_add` — those mean what they say in every build.

**Compile time is not affected by the setting.** A constant *is* its value
(§2.5), so one whose arithmetic does not fit its type is an error in every build:

```nest
P: u8 :: 200 * 2                    // error: `400` does not fit in `u8`
P: u8 :: cast.<u8>(200 * 2)         // 144 — the low bits, asked for in writing
BIG :: 200 * 2                      // 400 — a comptime_int has no width
```

String literals are open in the same way: a literal is a `comptime_str` that
settles on `str`, `[]u8` or `[]char` at its use site and defaults to `str`
(§1.5). A byte-string literal `b"..."` is not open — it is a `[]u8`.

The widths of `isize` and `usize` are the **target's**, so whether a
`comptime_int` fits one is a question about the machine being compiled for, not
about the source.

## 3.2 Pointers (`*T`, `*mut T`, `&x`)

Pointers are Go-style: explicit in type and at the point of taking an address,
automatically dereferenced on use, garbage-collected, and **without pointer
arithmetic**. They are **immutable by default**; write access is opt-in.

```
*T          read-only pointer to a T (cannot write through it)
*mut T      pointer through which the pointee may be mutated
&expr       address-of: yields *T, or *mut T from a mutable place
```

- **Immutable by default.** `*T` is a read-only view; writing `p.field = x`
  through a `*T` is a compile error. Use `*mut T` to mutate the pointee. `&x` of
  a `let` (mutable) place can yield `*mut T`; `&x` of a `const` place yields
  `*T`. Reference mutability is orthogonal to binding mutability (`let`/`const`;
  see [02-declarations-and-bindings.md](02-declarations-and-bindings.md)).
- **Auto-deref.** Field access, method calls, and indexing through a pointer do
  not require an explicit deref: given `self: *CatImage`, `self.url` reads the
  field. The **postfix** `p.*` yields the whole pointee when needed (Zig-style;
  there is no prefix `*p`).
- **Never null.** A `*T` / `*mut T` always points at a live value; there is no
  null pointer and no null literal. Absence is `Option.<*T>` (`.none`). A
  genuinely nullable raw pointer exists only for C interop as `c.ptr.<T>` (see
  [11-c-ffi.md](11-c-ffi.md)).
- **GC-managed.** Taking `&x` is always safe; the collector keeps the pointee
  alive while the pointer is reachable. No lifetime annotations, no manual free.
- **No arithmetic.** `p + 1` is a type error. Iterate slices for sequential
  access.

## 3.3 Composite types

### Structs

A struct type has three shapes, matching enum-variant syntax:

```
struct = [ directive ]* 'struct' [ struct_body ]
struct_body =
    '{' { field | comptime_item } '}'          // record struct
  | '(' type { ',' type } ')'                   // tuple struct
  | (* nothing *)                               // unit struct
field = [ attribute ]* identifier ':' type ','
```

```
CatImage :: struct {                 // record struct
  id: CatId,
  url: str,
  width: int32,
  height: int32,
}

Pair   :: struct(int, int)           // tuple struct; fields are .0 and .1
Marker :: struct                     // unit struct; a single value `Marker`
```

Fields are private unless the struct says otherwise — `@public(all)` for all of
them, `@public(fields: package)` for the package that declares it — or the field
is individually `@public` / `@public(package)`. A private field is still
reachable from the namespace the struct is declared in and from namespaces
nested inside it, which is where its impls and the functions written beside it
are (§4.4). Inside a struct that opened its fields, an individual one may be
re-hidden with `@private` (see
[09-directives-and-attributes.md](09-directives-and-attributes.md)). A record
body may also contain compile-time items such as `comptime_assert(...)` (see
[06-expressions-and-operators.md](06-expressions-and-operators.md) §6.10).

Struct layout is affected by the directives `#packed`, `#align(N)`, and `#raw`
(§9). Struct values are built with a **composite literal**:

```
Type { field: value, ... }        // named record
Type(a, b)                        // named tuple struct
.{ field: value, ... }            // inferred record (from context)
.{ a, b }                         // inferred tuple struct (from context)
```

When the context type is a tuple struct, a positional inferred literal builds it:
`const x: MyType := .{ a, b }` is identical to `const x := MyType(a, b)`.

### A literal names every field, or spreads the rest

A record literal must supply **every** field. There are no field defaults: a
declaration such as `P :: struct { x: i32 := 1 }` is rejected, because a default
there makes `P { }` build something a reader cannot see from the literal.

What a type gets instead is a `Default` impl and the `..` **spread**, which put
the same convenience behind one visible token:

```nest
{ Default } :: import <core/default>

P :: struct { x: i32, y: i32, z: i32 }
impl Default for P {
  default :: func () -> P { return P { x: 0, y: 0, z: 0 } }
}

P { x: 5, ..Default.default() }     // y and z come from the default
P { x: 5, ..base }                  // ...or from any other P
.{ x: 5, ..base }                   // and the inferred form spreads too
```

- The spread is **last**, and there is at most one: what followed it would have
  nothing to mean.
- It must be a value of **the type being built**. A different struct that happens
  to have the remaining field names is a type error, not a conversion.
- It is evaluated **once**, then read once per field it fills — so
  `..Default.default()` calls `default` a single time.
- Every rule that applies to a written field applies to a filled-in one: the
  expansion is ordinary field reads off the temporary.
- Named or inferred, both spread. The fields a spread fills come from the
  literal's type, so `.{ x: 5, ..base }` works wherever the context supplies one.

`Default` is an ordinary trait in `core`, found by its `#lang("default")` tag:

```nest
@public Default :: #lang("default") trait {
  default :: func () -> Self
}
```

`Default.default()` has no receiver, so `Self` is decided by the context — the
literal it fills (§4.6). Implementing it is a choice, not a requirement; the
spread works with any value of the right type.

**Named vs. anonymous.** A `struct { ... }` written inline in a type position —
`x: struct { a: int, b: int }` — is an **anonymous** struct type. Anonymous
struct types are *structural* (two with the same fields are the same type). A
struct bound to a name with `::` is **nominal**: it is its own distinct type even
if another named or anonymous struct has identical fields, and it never
implicitly converts to or from them (use `cast`, or an `@using` field — §3.8,
§3.10). Only named structs can have `impl` methods; anonymous structs are plain
data.

### Arrays and slices

```
[N]T        fixed-length array of N elements (N is a compile-time constant)
[]T         read-only slice: a (ptr, len) view over a contiguous run of T
[]mut T     mutable slice: elements may be assigned through it
[N]mut T    fixed array whose elements may be mutated through this reference
```

The length is any **compile-time constant expression**: a literal, a named
constant, a `const` generic parameter, or arithmetic over those — `[8]T`,
`[SIZE]T`, `[N]T`, `[SIZE * 2]T` are all lengths. A *call* is not one, and that
is an ordering fact rather than a rule about lengths: a function's body is not
compiled until its types are known, and a length is one of those types.

An **empty slice has no pointer identity**. A slice of length 0 cannot be
read through, so the collector neither traces nor keeps alive what its pointer
points at, and after a collection that pointer is unspecified (but not null):
a sub-slice `s[s.len()..]` may point just past its object, which is the start
of whatever comes next. Comparing the pointers of two empty slices, or of an
empty slice and anything else, means nothing; their lengths are what to test.

Slices, like pointers, are **immutable by default**: `s[i] = x` is legal only
when `s : []mut T`. Indexing is `s[i]`, length is `s.len()`, sub-slicing is
`s[lo..<hi]` (see the range operators in
[06-expressions-and-operators.md](06-expressions-and-operators.md) §6.12).

A sub-slice **keeps the permission of what it was cut from**: `s[lo..<hi]` on a
`[]mut T` is a `[]mut T`, because it is the same elements. Anything else makes
writing to part of a buffer unsayable — a reader filling the tail of what it has
already read, or a container copying into the free half of its storage, has no
other way to name the region it may write. Cutting a sub-slice of an **array**
is the exception and yields a read-only `[]T`: a `[N]T` carries no mutability in
its type, since permission over an array's elements belongs to whatever holds
the array.

`.len()` is **not** compiler syntax. It is an ordinary inherent method the core
library declares on the built-in sequences — `impl <T> []T { len :: ... }` and
`impl <T, const N: usize> [N]T { len :: ... }` — whose body is the `len(s)`
intrinsic (§6.4). Writing it that way is what makes `a.len()`, `s.len()`, and the
std `Vector`'s `.len()` one spelling with one meaning; only `core` can declare it,
because only the defining package may write an inherent impl (§4.9). `len` may
also be called directly, and on a `[N]T` whose `N` is known it folds to a
compile-time constant.
Out-of-bounds indexing traps at run time (unless in an `#unsafe`
scope, §9) — and is a **compile error** when both numbers are known. A `[N]T`
carries its length in its type, so if the index is also a compile-time value the
comparison has an answer that no input and no build setting can change; `a[7]`
on a `[3]i32` is refused where it is written rather than compiled into a trap.
The rule is narrow on purpose: both numbers, or nothing. A slice has no length
until it runs, and an index the compiler cannot work out is not evidence of
anything — guessing at those is how a bounds checker starts rejecting correct
programs. A slice-of-structs may be laid out struct-of-arrays with the `#soa`
directive (§9). Growable sequences are the std `Vector` (§3.9).

Array **values** are written with composite literals — `.{ 1, 2, 3 }` (inferred),
`[_]T { ... }` / `[N]T { ... }` (explicit), `.{ 0; n }` (repeat) — see
[06-expressions-and-operators.md](06-expressions-and-operators.md) §6.2.
Brackets themselves never introduce a value; they build the type. A fixed array
`[N]T` **implicitly coerces to a read-only `[]T`** where a slice is expected, but
never to `[]mut T`. The coercion *is* taking the whole sub-slice: it means
exactly what writing `a[..]` means, and compiles to the same thing.

The length is **part of the type**: `[3]int32` and `[4]int32` are different
types and do not convert. `N` may be an integer literal, a constant, or a
`const` generic parameter (§5); `[_]T { ... }` leaves it to be inferred from the
literal that fills it.

### Enums (sum types)

```
enum = [ directive ]* 'enum' [ generics ] '{' { variant } '}'
variant = [ attribute ]* variant_name [ payload ] [ '=' const_expr ] ','
variant_name = snake_case_identifier
payload =
    '(' type { ',' type } ')'      // tuple payload
  | '{' field { field } '}'        // record payload
```

Variant names are **snake_case**. A variant may be bare, carry a positional
(tuple) payload, or carry a named (record) payload:

```
Response :: enum {
  ok(str),
  redirect(str),
  bad_request(str),
  not_found,
  internal_server_error(str),
}

Shape :: enum {
  circle { radius: f64 },
  rect   { w: f64, h: f64 },
  point,
}
```

Variants are constructed with a leading `.`, the enum type inferred from context:

```
return Response.redirect(cat.url)   // fully qualified
return .redirect(cat.url)           // inferred, in a Response context
return .rect { w: 3.0, h: 4.0 }     // record-payload variant
```

Enums are consumed by `match` (see
[07-patterns-and-matching.md](07-patterns-and-matching.md)). `Result` and
`Option` are ordinary enums provided by the prelude.

#### Explicit discriminants

Every enum value stores a **discriminant** — the number that says which variant
it holds. By default a variant's discriminant is its position, counting from
zero. A variant may state one instead:

```
Errno :: enum {
  ok      = 0,
  perm    = 1,
  noent   = 2,
  io      = 5,
  again   = 11,
}

Signed :: enum {
  invalid = -1,
  ready,              // 0
  done,               // 1
}

Bits :: enum {
  read  = 1 << 0,
  write = 1 << 1,
  exec  = 1 << 2,
}
```

- The value is a **constant expression**: a literal, a named `::` constant, or
  arithmetic over them, evaluated at compile time exactly as an array length is.
- A variant with no `= value` takes **one more than the variant before it**, the
  first being zero. So an enum nobody wrote a discriminant on has its positions,
  and `a = 3, b` makes `b` four.
- Two variants may not share a discriminant: a `match` could not tell them
  apart.
- Only a variant with **no payload** may be given one. A discriminant exists so
  that an enum can be given the numbering a C enumeration has, and a C
  enumeration has no payload to number.

The discriminant is what the value stores; the position is what
[12-reflection.md](12-reflection.md)'s `Variant.index` reports. They are the same
number only for an enum with no explicit discriminant in it, and `Variant` has
carried both since before this existed.

The **tag's type** follows from the discriminants: the narrowest integer that
holds every one of them, signed exactly when some variant's is negative. An enum
of fewer than 256 positional variants therefore still has a one-byte tag, and
`invalid = -1` above costs a sign rather than a wider tag. To fix the tag at the
type a C enumeration has instead, write `#repr("C")`
([09-directives-and-attributes.md](09-directives-and-attributes.md)).

### Tuples

```
(A, B, C)          tuple type
(a, b, c)          tuple value
t.0  t.1  t.2      positional access
```

`void` is the zero-element tuple `()`; a one-element tuple keeps its comma,
`(A,)` and `(a,)`.

#### Spreads

`..R` in a tuple type stands for every element of the tuple `R`: `(A, ..R)`
with `R = (B, C)` is `(A, B, C)`, and with `R = void` is `(A,)`. `R` must be a
tuple or `void` — a type parameter the use fills in, or a tuple written out,
which is spliced where it stands. `..` anywhere but in a tuple type (or
`Func(...)`'s argument list, which is one) is an error.

A type with a spread is matched against a tuple by position: with **one**
spread whose tuple is unknown, the elements before and after it pair up with
the tuple's ends, and the spread's `R` is the tuple of what is left between
them. With two unknown spreads (`(..P, ..Rest)`) nothing decides where one
ends, so one of them must already be known from earlier in the call — an
argument before the one being matched, since arguments are inferred in order.

```
first :: func <Rest> (t: (i32, ..Rest)) -> i32 { return t.0 }
first((1, true))                  // Rest = (bool,)

handle :: func <Rest, F: Func(*Context, ..Rest) -> Response> (f: F) -> void
handle({ ctx, db: *Db in ... })   // ctx: *Context from the bound; Rest = (*Db,)
```

A closure checked against a `Func` bound with a spread in `Args` takes the
fixed elements as the types of the parameters in those positions, so they may
be written without annotations; the parameters the spread covers are
annotated (§5.5).

## 3.4 Traits and dynamic dispatch

A `trait` is a set of method signatures a type can implement. Traits serve as
**static bounds** on generics (monomorphized, no vtable) and, explicitly, as
**dynamic trait objects** via `dyn`.

```
trait = [ directive ]* 'trait' '{' { trait_member } '}'
trait_member = method_sig | assoc_type | assoc_const
method_sig  = identifier '::' 'func' [ generics ] '(' params ')' [ '->' type ]
assoc_type  = identifier '::' 'type' [ ':' type { '+' type } ]  // trait bounds on the impl's choice
assoc_const = identifier '::' type [ ':=' expr ]                // a constant every impl supplies
```

```
ToJson :: trait {
  render :: func (self: *Self) -> str
}

Bounded :: trait {
  MAX: i32             // every impl must supply a value
  MIN: i32 :: 0        // ...unless the trait supplies one
  clamp :: func (self: *Self, n: i32) -> i32
}

impl Bounded for Volume {
  MAX :: 100           // MIN is inherited
  clamp :: func (self: *Volume, n: i32) -> i32 { ... }
}
```

- `Self` names the implementing type.
- An **associated constant** is `Name: T`, and reads as it looks: a constant of
  type `T` that every impl supplies. A trait may give it a **default** by adding
  `:: value`, which an impl may then omit — exactly as a method may have a
  default body.

  An impl writes `MAX :: 100`: the type is already fixed by the trait, so
  repeating it says nothing. Writing it anyway — `MAX: i32 :: 100` — is allowed
  and means the same thing.

  An associated **type** keeps the other shape, because it *is* the other thing:
  `Output :: type` declares one and `Output :: Vec3` binds it, both of which are
  `name :: <a type>`, which is what that shape means everywhere (§2.5).
  A trait with an associated type can still be made into a trait object — a
  `dyn` type pins the binding at the coercion (see below) — but an
  **associated constant** cannot (see Object safety).
- A type implements a trait through an anonymous impl namespace introduced by the
  `impl` keyword: `impl ToJson for CatImage { ... }`. The target is written in the
  header, so a trait may be implemented for a type not in the current namespace,
  and generic impls (`impl <T> ToJson for Storage.<T>`) cover whole families with
  most-specific-wins selection (see
  [04-namespaces-and-name-resolution.md](04-namespaces-and-name-resolution.md) §4.1, §4.8).
- **Static bound:** `func <T: ToJson>(...)` accepts any `T` implementing `ToJson`
  and is monomorphized — no vtable.
- **Dynamic dispatch:** the type `dyn ToJson` is a trait object. It is **unsized**
  — its size is the erased type's, which is precisely what the type no longer
  says — so it names a type only **behind a pointer**: `*dyn ToJson` (or
  `*mut dyn ToJson`) is a fat pointer, data + vtable. A bare `dyn ToJson` as a
  variable's type, a field, a parameter, or a slice element is an error; a slice
  *of pointers*, `[]*dyn ToJson`, is fine, because the pointer is what has the
  size. A `*T` coerces to `*dyn Trait` when `T: Trait` (and `*mut T` to
  `*mut dyn Trait`), or explicitly `cast.<*dyn ToJson>(&cat)` — the same
  unsizing, written out. Method calls on it dispatch through the vtable, with
  `Self` resolved to `dyn ToJson`:

```
const j: *dyn ToJson := &cat
io.println(j.render())              // virtual call

render_all :: func (xs: []*dyn ToJson) { ... }
```

#### Pinning associated types

A trait object's type carries only the erased trait's **associated
bindings** — what the coercion pinned its associated types to — not the full
set of trait arguments the static bound would have. A trait with no
associated types, like `ToJson`, pins nothing and `dyn ToJson` is the whole
type. A trait with associated types, like `Func` (§5.5)'s `Args`/`Output`, is
written `dyn T.<Name = Type, ...>`, the same `.<...>` associated-type-equality
syntax a bound uses (§3.7):

```
dyn Iterator.<Item = i32>          // pins Iterator's Item
```

**Every** associated type the trait declares must be pinned: `dyn Iterator`
alone is an error, because a call through the vtable answers `Self.Item`, and
nothing but the object's type can say what that is. A method called on a
`*dyn T.<Item = X>` answers in `X`.

`Func` additionally has its own call-shaped sugar (§5.5), which applies here
too: `dyn Func(i32) -> i32` is exactly `dyn Func.<Args = (i32), Output = i32>`,
just as the unerased bound is. `*dyn Func(A) -> R` is how a closure is stored
behind a pointer (§5.5); it is a different type from `*func(A) -> R` — a raw
function pointer has no data half for the vtable's `self` to point at, so a
`*func` does not coerce to `*dyn Func` (wrap it in a closure first).

### Object safety

A trait can be made into a trait object only if a vtable could hold it. The
following make it **not object-safe**, and each is reported *at the coercion*,
not at the trait's declaration — a trait nobody erases is under no obligation,
and most useful traits are not object-safe:

| Not object-safe | Why there is no slot for it |
|---|---|
| a method with no `self` receiver | the table is reached *through* the receiver |
| a generic method | one slot cannot stand for every instantiation |
| a method taking or returning `Self` **by value** | the size of `Self` is erased, so the caller cannot lay out the argument or result |
| an associated constant | a vtable holds code, not values |

`self: *Self` and `self: *mut Self` are always fine: a pointer is one word
whatever it points at. That is the whole rule — erasing the type erases the
*size*, and every row above is a place the size was still needed.

#### `Sized`, and methods for implementing types only

`Sized` (in the prelude, `core/ops`) is a marker trait the compiler implements
for **every type but `dyn T`**, whose size is what a trait object erased. A
trait's method may be bounded by it:

```
Iterator :: trait {
    Item :: type
    next :: func (self: *mut Self) -> Option.<Self.Item>
    map :: func <Self: Sized, B, F: Func(Self.Item) -> B> (self: Self, f: F) -> Map.<Self, F> { ... }
}
```

`<Self: Sized>` says the method exists for implementing types only, never for
`dyn T`. It has **no vtable slot**, so nothing in its signature — generic
parameters, `self` by value — counts against object safety: `Iterator` above
is object-safe, with `next` its one slot. Calling such a method on a `*dyn T`
is an error at the call ("it is bounded `Self: Sized`"), unless the pointer
type itself implements the trait — `core` has `impl <I: Iterator> Iterator for
*mut I`, so `it.map(f)` on a `*mut dyn Iterator.<Item = i32>` maps the pointer.

`Self` in a generic list is not a parameter: it is the trait's, and only a
trait's own method may bound it. `Sized` is the only bound it takes. A generic
parameter is sized without saying so — nothing holds a `dyn T` but through a
pointer — which is why `*mut I` above accepts `I = dyn Iterator`.

A method may also bound one of the trait's **associated types**, Rust's
`where Self::Item: Ord`:

```
max :: func <Self: Sized, Self.Item: Ord> (self: Self) -> Option.<Self.Item> { ... }
```

The body may use `Self.Item` as an `Ord`; each call proves it of the
receiver's `Item` (`floats.iter().max()` is an error: `f64` has no `Ord`).

`dyn` is the **only** place a vtable appears; everything else is static.

## 3.5 Function pointers

```
fn_ptr_type = '*' [ extern_spec ] 'func' [ generics ] '(' [ param_types ] ')' [ '->' type ]
```

A function is reached through a **pointer**, one word wide. A named function
used as a value is one:

```
double :: func (x: i32) -> i32 { return x * 2 }

table: [2]*func(i32) -> i32 := .{ double, triple }
table[0](3)                        // 6
```

A bare `func(...)` in a type position is an error: there is no function value to
hold on its own, only the address of one.

A **C callback** is `*extern("c") func(...)`. It is a different type from a Nest
function pointer of the same signature, because the two conventions pass an
aggregate differently (§11), so neither converts to the other: only an
`extern("c")` function is a `*extern("c") func`.

```
cmp :: extern("c") func (a: c.ptr.<c.anyopaque>, b: c.ptr.<c.anyopaque>) -> c.int { ... }
qsort(base, n, size, cmp)          // qsort's parameter: *extern("c") func(...) -> c.int
```

A **closure** is not a function pointer. It has a type of its own, and what it
and a function pointer have in common is the `Func` trait; see
[05-functions-and-generics.md](05-functions-and-generics.md).

## 3.6 The `Option` enum

Absence is modeled by the prelude enum `Option` (there is **no** `?T` sugar):

```
Option :: enum <T> {
  some(T),
  none,
}
```

`Option.<*CatImage>` is an optional pointer; `Option.<str>` an
absent-or-present string. There is no `nil`/`null`; the empty value is `.none`,
and a bare `T` coerces to `.some(value)` in an `Option` context.

An `Option` is consumed by `match` (exhaustive `.some(v)` / `.none`), by methods
(`unwrap_or(default)`), or by the `Try` operators `.?` / `.!` — which are not
special-cased to `Option`/`Result` but work on any type implementing the `Try`
trait (see [08-error-handling-and-defer.md](08-error-handling-and-defer.md)).

## 3.7 Generic type application (`.<...>`)

A generic type or function is instantiated with the `.<...>` turbofish:

```
Result.<T, models.FetchError>
client.get.<[]CatImage>(url)
cast.<HttpPort>(8080)
```

Type arguments are **usually inferred** from context, so `.<...>` is frequently
unnecessary (`cast(self.id)` with the target inferred, `Vector.new()` with `T`
inferred from later use). When some arguments should be inferred and others
fixed, the placeholder `_` requests inference of a position:

```
make.<[]_>(1024)          // element type inferred from context
collect.<_, str>(iter)  // first type-arg inferred, second fixed
```

A turbofish argument may also be an **associated-type equality**, `name = type`,
which pins an associated type of the instantiated trait rather than supplying a
positional parameter:

```
Iterator.<Item = int32>          // the Iterator trait with Item fixed to int32
Trait.<K, Value = V>             // mixed: positional K, plus Value = V
```

This is chiefly used to write bounds (see
[05-functions-and-generics.md](05-functions-and-generics.md) §5.4). `name` names
an associated type declared by the trait, and `name = type` is unambiguous
against a positional type argument because a type is never followed by `=` here.

The `.<` token disambiguates generic application from `<` comparison (see
[01-lexical-structure.md](01-lexical-structure.md)). Whether an omitted turbofish
is filled in by inference is resolved between the AST and IR stages.

## 3.8 Type identity and equivalence

- **Named types are nominal.** Identity is the declaration, not the structure.
  Every `::`-bound named type — including every named `struct` and `enum` — is
  its own type, as if it were `distinct`. Two named structs with identical fields
  are **different types**; a named struct and a structurally-identical anonymous
  struct are **different types**. `distinct T` is the same nominal rule applied to
  a non-aggregate underlying type.
- **Anonymous types are structural.** Types written inline without a name — an
  anonymous `struct { a: int, b: int }`, `*T`, `*mut T`, `[]T`, `[]mut T`,
  `[N]T`, `(A, B)`, `func(...)`, `Option.<T>`, `dyn Trait` — are equal when their
  components (and, for structs, the set of field name→type) match. Two anonymous
  `struct { a: int, b: int }` are the same type.
- **No implicit conversions across nominal boundaries.** A named struct does not
  implicitly convert to another named struct, nor from a named struct to its
  anonymous structural twin; nor do numeric types convert, nor a `distinct T` and
  its underlying `T`. All such conversions are an explicit `cast` (permitted when
  the layouts are compatible). There are exactly **two** implicit struct→struct
  coercions:
  1. via an `@using` field (§3.10);
  2. **from an anonymous struct value to a matching named struct** — a value whose
     type is an anonymous `struct { … }` implicitly coerces to any named struct
     with the same field name→type set. This is one-way: a *named* struct never
     implicitly becomes anonymous (that direction needs an explicit `cast`).

  Composite literals `.{ ... }` are a further exempt case: they are untyped until
  context assigns them a type — they *become* the expected named or anonymous
  struct rather than converting from one.

  ```
  P :: struct { x: int, y: int }
  const a := .{ x: 1, y: 2 }       // anonymous struct value
  const p: P := a                  // OK: anonymous -> named P
  const q: struct{x:int,y:int} := cast.<struct{x:int,y:int}>(p)  // named -> anon: explicit
  ```
- The mutability coercions still hold: `*mut T` coerces to `*T` and `[]mut T` to
  `[]T` (dropping write access), never the reverse.

## 3.9 Dynamic arrays: `Vector`

There is no built-in growable array; it is the std struct `Vector.<T>`, built on
the `new` / `make` allocation intrinsics (see
[06-expressions-and-operators.md](06-expressions-and-operators.md) §6.9):

```
let xs := Vector.<int>.new()           // empty, T inferred where possible
let ys := Vector.<int>.with_capacity(16)
xs.push(1)
xs.push(2)
const view: []int := xs.slice()        // borrow as a read-only slice
```

Maps and other containers (`HashMap.<K, V>`, …) are likewise std structs with
`.new()` constructors.

## 3.10 `@using` fields

An `@using` attribute on a struct field whose type is a struct, a generic
parameter, or a pointer to either marks that field as one the outer struct
**lends from** — a deliberately narrow Odin-style `using`. `@using` applies only
to struct fields; it is not permitted on function parameters, locals, or
imports. **At most one** field per struct may be `@using`.

```
Transform :: struct { x: f32, y: f32, angle: f32 }

Entity :: struct {
  @using t: Transform,     // Entity lends Transform's members
  hp: int,
}
```

It has three effects, each filling in only what the outer struct lacks:

1. **Implicit upcast.** The outer struct implicitly coerces to the `@using`
   field's type. An `Entity` value coerces to `Transform` (yielding a copy of
   `t`); a `*Entity` / `*mut Entity` coerces to `*Transform` / `*mut Transform`
   (the address of the sub-object, `&e.t`, zero-cost). Internally the coercion is
   just "take `e.t`":

   ```
   translate :: func (t: *mut Transform, dx: f32, dy: f32) { ... }
   translate(&mut e, 1.0, 0.0)     // &mut Entity coerces to *mut Transform
   ```

2. **Field promotion.** `e.x` where `Entity` has no field `x` is `e.t.x`, read
   and written alike (`e.angle = 0.0`). The outer struct's own fields win: with
   both an `Entity.hp` and a `Transform.hp`, `e.hp` is the entity's.

3. **Method calls.** `e.method()` where `method` is defined on `Transform` (and
   not on `Entity`) resolves through the upcast, binding the receiver to `&e.t`
   (see [04-namespaces-and-name-resolution.md](04-namespaces-and-name-resolution.md) §4.6).

**One hop.** Only the `@using` field's own members are lent: if `Transform`
itself had an `@using` field, its members would not reach `Entity`. The same
holds for the upcast.

**A generic parameter** lends whatever a use makes it: with `Json :: struct <T>
{ @using value: T }`, a `Json.<User>` has `User`'s fields and methods, and a
`Json.<i32>` has none to lend but still upcasts to `i32`.

**Privacy.** The `@using` field is named under its own visibility like any
other field — a private one cannot be read by name outside its struct's
namespace — but what it lends is not gated on it: a private `@using` field
still promotes the lent type's (visible) fields and methods and still upcasts.
That is how a wrapper hides its field and exposes only what it wraps:

```
Json :: struct <T> { @using _value: T }     // `data._value` is private
data.name                                    // `User`'s field, lent
```

**One per struct.** Allowing a single `@using` field keeps the upcast target,
field promotion and method resolution unambiguous — there is never a question of
*which* embedded type a value coerces to, or whose member `e.x` means. Two
`@using` fields in one struct is a compile error.
