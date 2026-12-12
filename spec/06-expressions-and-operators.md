# 06 — Expressions and Operators

Almost everything is an expression. Blocks, `match`, and `if`/`else` produce
values; statements are expressions used for effect.

## 6.1 Primary expressions

```
primary =
    literal                     // 42, 3.14, "s", f"...", 'c', true, false
  | identifier
  | call                        // an intrinsic is an ordinary call (see 6.4)
  | 'self' | 'Self'
  | '(' expr ')'                // grouping
  | '(' expr { ',' expr } ')'   // tuple
  | composite_literal
  | closure                     // { x in ... }, func (...) -> T { ... }   (see 05)
  | if_expr | block
  | 'import' string             // compile-time namespace value (see 04)
```

## 6.2 Composite literals

```
composite_literal =
    type '{' composite_body '}'          // typed: record OR array (chosen by the type)
  | type '(' [ args ] ')'                // typed tuple struct
  | '.{' composite_body '}'              // inferred: record | array | tuple (by context)
  | '.' variant_name [ payload_args ]    // enum variant (see below)

composite_body =
    [ field_init { ',' field_init } ]    // named entries      -> record / struct
  | [ expr { ',' expr } ]                // positional entries -> array / tuple
  | expr ';' expr                        // repeat: value ; count -> array
field_init = identifier ':' expr
```

```
http.Router { logging: true }              // typed record
Client {}
Pair(1, 2)                                 // typed tuple struct
.{ id: id, url: url, width: w, height: h } // inferred record (from context)
```

The `.{` form defers the type to context (a `return` type, a `let` annotation, a
parameter type, an element type). Whether a positional `.{ ... }` is an array, a
tuple, or a **tuple struct** is likewise decided by the expected type: with a
tuple-struct context, `.{ a, b }` is identical to the named form `MyType(a, b)`.
Anonymous struct values built with a named-field `.{ ... }` further coerce into
any matching named struct (one-way; see [03-types.md](03-types.md) §3.8).

### Array and slice literals

Brackets `[ ]` build **types** and index/slice; array **values** use the
composite-literal forms. The inferred literal is `.{ ... }`; the explicit form
prefixes the array/slice type:

```
.{ 1, 2, 3 }             // inferred array (or tuple) -> here [3]int by context
[_]int { 1, 2, 3 }       // explicit element type, length inferred
[3]int { 1, 2, 3 }       // explicit type and length
[]int  { 1, 2, 3 }       // slice literal (backing array allocated)
.{ 0; 16 }               // repeat: sixteen zeros (inferred [16]int)
[16]uint8 { 0; 16 }      // typed repeat
.{ .{1, 2}, .{3, 4} }    // nested -> [2][2]int by context
```

A fixed array `[N]T` **implicitly coerces to a read-only slice `[]T`** wherever a
slice is expected; it never coerces to `[]mut T` (mutation needs an explicitly
mutable source). See [03-types.md](03-types.md) §3.3.

### Inferred enum variants (snake_case)

A variant written with a leading `.` and no enum qualifier takes its enum type
from context. Variant names are snake_case:

```
return .redirect(cat.url)          // Response.redirect, inferred
return .err(.network_error("..."))  // Result.err wrapping FetchError.network_error
return .rect { w: 3.0, h: 4.0 }     // record-payload variant
```

Both the outer and inner variants infer their enums from the expected type.

## 6.3 Postfix expressions

```
postfix =
    postfix '.' identifier         // field / member access
  | postfix '.' integer            // tuple element
  | postfix '.<' type_or_'_' { ',' type_or_'_' } '>'   // generic instantiation
  | postfix '(' [ args ] ')'       // call
  | postfix '[' expr ']'           // index
  | postfix '[' range_expr ']'     // slice (range_expr uses ..< / ..= / ..)
  | postfix '.*'                   // dereference a pointer (Zig-style postfix)
  | postfix '.?'                   // Try: unwrap-or-return           (see 08)
  | postfix '.!'                   // Try: unwrap-or-abort            (see 08)
  | postfix '.match' match_block   // match on the receiver           (see 07)
```

Member access auto-dereferences pointers: `self.url` works whether `self` is
`CatImage`, `*CatImage`, or `*mut CatImage`. When the whole pointee is needed,
`p.*` dereferences explicitly.

`.?` and `.!` are the two `Try` operators (not special-cased to `Option` /
`Result` — they work on any `Try` implementor):

| Form | Behavior | Failure case |
|------|----------|-------------|
| `x.?` | yields the success value | **returns** the failure from the enclosing function |
| `x.!` | yields the success value | **aborts** (calls `unwrap`) |

There is no bare `expr?`; propagation is always the explicit `.?`. See
[08-error-handling-and-defer.md](08-error-handling-and-defer.md) for the `Try`
trait.

`.match` is postfix so a value flows left-to-right into its analysis:

```
result.match { .ok(cats) => ..., .err(e) => ... }
```

## 6.4 Intrinsics (`#intrinsic`)

An intrinsic is an **ordinary function declared in `core`, with no body**, marked
`#intrinsic`. The compiler supplies the body — an instruction, a constant, or
nothing at all — and everything else about it is ordinary: it has a signature,
it takes turbofish type arguments, it infers, it can be passed around, and it is
documented where every other function is documented.

```nest
// core/mem/mem.nest
@public size_of  :: #intrinsic("size_of") func <T> () -> usize
@public align_of :: #intrinsic("align_of") func <T> () -> usize
@public cast     :: #intrinsic("cast") func <T, U> (x: U) -> T
```

The tag in the directive is what identifies the intrinsic; a bare `#intrinsic`
defaults it to the declared name (§9). `cast` takes its **target type first** so
that `cast.<u8>(n)` pins `T` and leaves `U` to be inferred from the argument —
that is ordinary partial-turbofish inference, not a rule about `cast`.

There is no `$name` form. A separate namespace for compiler-provided functions
bought nothing: it split the library in two, meant the signatures lived in the
compiler where no reader of `core` could see them, and made every new intrinsic a
change to the language's lexer rather than a line in a library. `#intrinsic` says
the same thing where it belongs, next to the declaration it describes.

The directive marks the **direction**: `#lang("...")` is the compiler *looking
up* an item core provides; `#intrinsic` is core declaring an item the compiler
*fills in*. A bodyless function that is neither is a trait requirement (§5); one
at namespace scope with no `#intrinsic` and no `extern` is an error.

The intrinsics (extensible; not a closed list):

| Intrinsic | Purpose |
|-----------|---------|
| `cast.<T>(x)` / `cast(x)` | explicit type conversion (§6.5) |
| `transmute.<T>(x)` | reinterpret the bits of `x` as `T` (same size) |
| `new.<T>()` | allocate one zeroed, GC-managed `T`; yields `*mut T` (§6.9) |
| `zeroed.<T>()` | a `T` whose every byte is zero, as a value — no allocation |
| `make.<[]T>(len[, cap])` | allocate a zeroed, GC-managed slice (§6.9) |
| `size_of.<T>()` / `align_of.<T>()` | layout queries (`usize`), `#const` |
| `len(x)` | element count of an array or slice (`usize`); the core library's `.len()` method is written in terms of it |
| `drop(p)` | free `p`'s object now, rather than when the collector next runs (§6.9) |
| `comptime_assert(cond)` | compile-time assertion (§6.10); `assert` is the run-time one and is an ordinary `core` function |
| `trap()` | stop the process immediately, without unwinding — the last instruction of a panic |
| `embed_file("path")` | splice a file's bytes as a compile-time `[]u8` |
| `gc_collect()` | request a collection now (§6.4.1) |
| `gc_keep_alive(x)` | keep `x` reachable up to this point (§6.4.1) |
| `gc_pin(p)` | pin `p`'s object for good (§6.4.1) |
| `gc_leak(p)` | keep `p`'s object alive until `drop(p)` (§6.4.1) |
| `wrapping_add`, `checked_add`, `saturating_add`, … | integer operations with a stated overflow behaviour; inherent methods on `int.<N>` / `uint.<N>` (§3.1) |

```nest
const bits := transmute.<u32>(3.14)
const p    := new.<CatImage>()
const n    := size_of.<CatImage>()
DATA :: embed_file("logo.png")            // []u8 baked into the binary
```

The ones that are **operations on a value** are inherent methods rather than free
functions, so they read like the rest of the language: `x.wrapping_add(y)`, not
`wrapping_add(x, y)`. The ones that are questions about a *type* stay free
functions, because there is no value to hang them off.

`panic(msg)` is **not** in this table, and that is the point: it is an ordinary
function in `core` (§8) that calls the replaceable panic handler, and `trap` is
the one part of it no library can write. Nothing about `panic` needs the compiler
except its `#lang("panic")` tag, which is how a trapped overflow or an index past
the end of a sequence reaches the same function a written `panic(...)` does.

Which of these names are in scope unqualified is the prelude's business (§4.6):
`cast`, `panic` and `size_of` are, the rest are reached through an import.

Many intrinsics are usable at compile time (they behave as `#const`), which is
why `cast(8080)` and `embed_file(...)` may appear on the RHS of `::`.

### 6.4.1 Garbage-collector intrinsics

Memory is collected automatically and none of these is needed by ordinary code.
They exist because two things the collector cannot see from the outside — a
pointer that has escaped to C, and a pointer C will hold for longer than one call
— have no other expression. All four return `void`: what they do is change what
the collector may do next.

The collector is **precise** and may **move** objects. It finds them from its
roots: every local still read after the point where it runs, every `#static`
whose type can hold a reference (§2), the objects `gc_leak` keeps, and the
pinned ones; from
there it follows exactly the words each object's type says are references.
Moving an object updates every reference to it, so a program never observes
an address change — except through an empty slice, whose pointer has no
identity (§3.3), and through an address converted to an integer or handed to
C, which is what pinning is for. Storing a reference into an object may cost
a few instructions (a *write barrier*) so the collector can tell which old
objects point at new ones; it is invisible to the program.

| Intrinsic | Meaning |
|---|---|
| `gc_collect()` | Request a collection now. A hint, not a guarantee. |
| `gc_keep_alive(x)` | A no-op that **counts as a use**, so `x` stays reachable up to this point. |
| `gc_pin(p)` | Pin the object `p` points into for good: alive and immovable until `drop`. |
| `gc_leak(p)` | Keep the object alive until `drop(p)`, reachable or not. |

`gc_keep_alive` exists for one specific failure. A value's live range ends at
its last **read**, so this is wrong:

```
let buf := make.<[]u8>(1024)
let p   := &buf[0]
c_write(p)                 // `buf` is already dead here — nothing reads it again
```

The collector may move or free `buf` during the call even though C is using its
address. `gc_keep_alive(buf)` **after** the call extends the live range across
it.

**Pinning** is for handing C an address it uses while the program runs on — a
callback registration, a buffer the other side keeps. A pinned object is a root
and is never moved, so the address C holds stays its object's address and the
object stays alive, whether or not the program still reaches it. A pin is on the
whole object a pointer points into, interior pointers included, and pins are
counted.

The usual pin ends: `mem.pin(p)` (`core/mem`, §11.2) returns a `Pin.<T>`
handle, and `.release()` on it takes the pin off. `mem.new_pinned` and
`mem.make_pinned` allocate an object that starts out pinned, and return the
handle for that pin. `gc_pin(p)` is a pin with no handle, which lasts until
`drop(p)` frees the object. Freeing an object ends all of its pins.

`gc_leak(p)` is that reference when the program has nowhere to put one: the
object stays alive whether anything reaches it or not, until `drop(p)` releases
it. Without the `drop` it lives as long as the process — a leak, by request.

## 6.5 `cast`

`cast` is the sole explicit conversion intrinsic. Two forms:

```
cast.<T>(expr)      // convert expr to the named target type T
cast(expr)          // convert expr to the contextually-expected type
```

```
cast.<HttpPort>(8080)                  // int literal -> distinct u16
cast.<*dyn ToJson>(&cat)               // *CatImage   -> ToJson trait object
const raw_id: str := cast(self.id)     // CatId       -> str (target from annotation)
```

`cast` covers numeric widening/narrowing, `distinct` ↔ underlying, `*mut T` →
`*T`, pointer → `*dyn Trait`, `*T` → `c.ptr.<T>` (see
[11-c-ffi.md](11-c-ffi.md)), and any conversion the type system defines as
legal. It never performs a disallowed conversion — illegal casts are compile
errors, not run-time coercions.

### A written `cast` may lose; an inserted one may not

A `cast` **the program writes** is allowed to lose precision. Narrowing an
integer keeps the low bits, and narrowing a float rounds — exactly what the
machine does, and exactly what the program asked for. This holds at compile time
too, so a constant and the same expression at run time are the same number:

```
A :: 400
X: u8 :: cast.<u8>(A)          // 144 — the low 8 bits, as at run time
Y: u8 :: cast.<u8>(300)        // 44
Z: f32 :: cast.<f32>(3.5e40)   // inf
```

The conversion the **compiler inserts** to settle an untyped literal on the type
its use site asked for (§1.5, §2.5) may not. Nothing in the source said `300`
should become `44`, so a literal the target cannot hold is an error:

```
let y: u8 := 300               // error: the literal `300` does not fit in `u8`
let z: f32 := 3.5e40           // error: the literal `3.5e40` does not fit in `f32`
let ok: u8 := cast.<u8>(x)     // fine for any integer `x` — it was written
```

"Cannot hold" is exact for integers: the value keeps its arbitrary precision
until it settles, so the check is exact however the number was written. For
floats it means the width loses the number *entirely* — a finite value that
overflows to infinity, or a non-zero one that underflows to zero. Ordinary
rounding is not an error and cannot be: `0.1` is no more exact in `f64` than in
`f32`, so `const e: f32 := 0.1` is a `f32`'s nearest value to `0.1`.

A string literal has nothing to check: every type a `comptime_str` may settle on
(§1.5) holds all of it.

## 6.6 Prefix and unary operators

```
unary =
    '&' unary        // address-of      -> *T
  | '&' 'mut' unary  // mutable address -> *mut T (place must be mutable)
  | '-' unary        // numeric negation
  | '!' unary        // boolean not   (also spelled `not`)
  | '~' unary        // bitwise not
  | '*' type         // (type position only) pointer type
```

Dereference is **not** a prefix operator; it is the postfix `p.*` (§6.3). The
prefix `*` appears only in type positions (`*T`, `*mut T`).

### Where `&` points: escape and promotion

`&x` may be taken of anything — a local, a parameter, a field of one, an
element of a local array, or a **temporary** (`&P { x: 1 }`, `&{ x in x + 1 }`,
`&make(sp)`). A pointer is always valid while it is reachable (§3.2), so what
`&` points at lives as long as the pointer does:

- When the address **does not escape** the function, the operand stays in the
  frame, and `&x` is the address of its slot. This is the common case —
  `v.push(1)`, `bump(&mut n)`, `const p := &pt; p.x` — and costs nothing.
- When it **escapes**, the operand is **promoted**: the compiler places it in
  an object the collector owns, initialized with the operand's value, and `&x`
  is that object's address. Every later use of a promoted local reads and
  writes the object, so the frame and the pointer see the same value.

An address escapes when it, or a pointer derived from it, can be reached once
the function has returned. *Derived* means `&x.field`, `&arr[i]`, a sub-slice,
a `cast`/`transmute` of it, a `*dyn` made from it, a call's result that hands
its argument back, and any **value holding one** — a struct, tuple or enum
value built with it, a closure copying it, a field read out of such a value,
`&` of such a value, and a local any of these is bound or assigned to. It
escapes when such a value is:

1. **returned** from the function (or given to `break`);
2. **stored through a pointer** — into memory that is not one of the
   function's own locals;
3. **passed to a call that keeps it**: a callee keeps an argument when, in its
   own body, that parameter escapes by these same rules. A call through a
   `*dyn`, a function pointer, or to a function with no body in the
   compilation keeps everything it is given. A callee that only *returns* a
   parameter does not keep it — the call's result is derived instead.

```
Holder :: struct { p: *P }

stays :: func () -> i32 {
    const h := Holder { p: &P { x: 1 } }   // stays in the frame: h does not escape
    return h.p.x
}
goes :: func () -> Holder {
    return Holder { p: &P { x: 2 } }       // promoted: returned inside a Holder
}
handler :: func () -> *dyn Func(i32) -> i32 {
    const n := 10
    return &{ x in x + n }                 // promoted: the closure outlives the call
}
```

The analysis is **flow-insensitive**: a local that holds a derived pointer on
one path is taken to hold it on all of them, and an address that escapes on one
path is promoted on every path. It may therefore promote something that could
have stayed — which costs an allocation — and never the reverse. A promoted
object is an ordinary collected object: it is traced from wherever a pointer to
it is live, and freed once none is.

## 6.7 Binary operators and precedence

Highest to lowest; same-row operators associate left-to-right unless noted.

| Level | Operators | Notes |
|-------|-----------|-------|
| 1 | postfix `.` `.<>` `()` `[]` `.*` `.?` `.!` | tightest |
| 2 | prefix `&` `&mut` `-` `!` `~` | unary |
| 3 | `*` `/` `%` | multiplicative |
| 4 | `+` `-` | additive |
| 5 | `<<` `>>` | shifts |
| 6 | `&` | bitwise and |
| 7 | `^` | bitwise xor |
| 8 | `\|` | bitwise or |
| 9 | `==` `!=` `<` `<=` `>` `>=` | comparison (non-associating) |
| 10 | `&&` / `and` | logical and (short-circuit) |
| 11 | `\|\|` / `or` | logical or (short-circuit) |

Comparison operators do not chain: `a < b < c` is a parse error; write
`a < b && b < c`. `and`/`or` are exact synonyms for `&&`/`||`. Bitwise operators
require integer operands. Mixing signed/unsigned or differing widths requires an
explicit `cast`.

Precedence and associativity are **purely syntactic**: they decide how an
expression parses into a tree, before any meaning is attached. What each operator
*does* is then defined by a core-library trait (§6.13).

The built-in numeric types satisfy those traits too, but not through source
`impl`s: they are width-parameterized (`u4096` is as real as `u8`), so there is
no finite set of impls to write. The compiler instead carries one **builtin row**
per primitive operator, and the trait solver considers those rows *uniformly with
user impls* when selecting. A primitive `a + b` and a `Vec3 + Vec3` therefore go
through the same selection and reach the same call shape; the row simply marks
the result as a machine instruction rather than a function body. Two consequences
are worth knowing: bitwise and shift rows apply to integers only, and a user impl
for a primitive is exactly as specific as the row, so it is an ambiguity rather
than an override (and is refused outright by coherence — §4.9).

## 6.8 Block and `if` as expressions

```
block = '{' { statement } [ expr ] '}'
```

A block evaluates to its trailing expression (or `void`). `if`/`else` is an
expression whose arms are blocks of a common type:

```
const label := if port == 80 { "http" } else { "custom" }
```

The trailing expression is what supplies a value to an enclosing `let`/`const`,
a `match` arm, an `if` arm, or any other expression position:

```
const area := shape.match {
  .rect { w, h } => {
    const scaled := w * dpi
    scaled * h            // trailing expr -> this arm's value
  },
  .point => 0.0,
}
```

**A `func` body is the sole exception:** its trailing expression is **not** an
implicit return — a function returns `void` unless it uses `return` (see
[05-functions-and-generics.md](05-functions-and-generics.md) §5.1). Blocks used
as expressions (arms, `let` initializers, nested `{ … }`) do yield their tail;
only the outermost function-body block discards it.

Loops and iteration have their own chapter (see
[10-loops-and-iteration.md](10-loops-and-iteration.md)); a `loop` exited with
`break value` yields that value.

## 6.9 Allocation intrinsics (`new`, `make`, `drop`)

The language is garbage-collected, so a free is never *required*. Fresh memory
comes from two intrinsics; std containers (`Vector`, `HashMap`, …) are built on
top of them.

```
new.<T>()               // one zeroed, GC-managed T          -> *mut T
make.<[]T>(len)         // zeroed slice of `len` elements    -> []mut T
make.<[]T>(len, cap)    // as above, with reserved capacity
drop(p)                 // free `p`'s object now             -> void
```

```
const cat := new.<CatImage>()          // *mut CatImage, all fields zeroed
const buf := make.<[]uint8>(1024)      // []mut uint8, zeroed
let   xs  := Vector.<int>.new()         // std, wraps make internally
```

Memory is zero-initialized unless the element type is `#raw` (see
[09-directives-and-attributes.md](09-directives-and-attributes.md)), in which
case it is left uninitialized and reads are only permitted in `#unsafe` scopes.

Both allocate from the program's global allocator (`#lang("global_allocator")`,
whose type implements `core.mem.Allocator`). Each call hands it the size, the
alignment, and the allocated type's **descriptor** (`*core.mem.Desc`): a
read-only table the compiler emits once per allocated type, saying which words
of the object are references and of what kind (pointer, slice data pointer,
`dyn` data pointer; an enum's by variant). `make.<[]T>` passes `T`'s
descriptor marked as an array. A collector uses it to trace precisely; an
allocator that does not trace ignores it.

### `drop`, and why it is not `#unsafe`

`drop(p)` releases an object before the collector would have. The compiler
already does exactly this wherever it can prove an object does not outlive the
scope that made it (`design/lir.md` §5); `drop` is that same operation written by
hand, for the cases the proof cannot reach — a buffer finished with well before
its scope ends, say.

Writing it **takes the question on**, and the language holds you to the part it
can check:

- the compiler stops inserting a drop of its own for that value, so the object is
  freed once;
- **using the name afterwards is a compile error**, along with dropping it twice
  and dropping — inside a loop — something declared outside it.

```
let p := new.<Node>()
let v := p.*.x
drop(p)
return p.*.x            // error: `p` is used after it was dropped
```

Assigning to the name gives it an object again and clears the state. What the
check cannot see is an **alias** made before the drop:

```
let q := p
drop(p)
q.*.x                   // not caught
```

Catching that wants ownership, which this language does not have. So `drop` is
the one intrinsic whose correctness is partly the author's, which is also why the
parameter is `*mut T`: freeing an object is the most destructive write there is,
and the permission to do it belongs in the type.

## 6.10 Compile-time statement items (`comptime_assert`)

Intrinsic calls that return `void` can be used as standalone statements — not
only inside function bodies, but also as **items** inside a `struct`, `enum`,
`trait`, or `namespace` body. `comptime_assert(cond)` is the canonical case: a
compile-time assertion. A body entry is therefore
`field | variant | decl | comptime-statement`.

```
Header :: #packed struct {
  comptime_assert(size_of.<Self>() == 64)   // static check
  magic: u32,
  len:   u32,
}
```

`comptime_assert` is checked during compilation and produces **no run-time
code**: the condition is evaluated by the compiler, a false one stops the build,
and nothing at all is emitted either way.

### `comptime_assert` and `assert`

The two are different tools and the names say which is which:

| | when it runs | on failure | what it costs at run time |
|---|---|---|---|
| `comptime_assert(cond)` | while compiling | the build stops | nothing; no code is emitted |
| `assert(cond[, msg])` | while running | panics | the condition and a branch |

`assert` is an ordinary function in `core` (`core/fail`), in the prelude, and
**not** an intrinsic. It is a `panic` with a condition in front of it:

```
assert :: func (cond: bool, msg: str := "assertion failed",
                loc: Location := #caller_location) -> void
```

Being a plain function is the point. It reports the line that *called* it
(§5.2), and it fails through `#lang("panic_handler")` — so a program that
replaced the panic handler has replaced what a failed assertion does too,
rather than facing a second and less replaceable way to stop
(see [08-error-handling-and-defer.md](08-error-handling-and-defer.md)).

## 6.11 Interpolated strings

`f"...{expr}..."` is sugar for a **format buffer, one `display` call per piece,
and the bytes that came out**. It is an ordinary expression of type `str`:

```
f"Invalid dimensions: {w}x{h}"
// ==>
// {
//   let mut __fmt := format.start()
//   "Invalid dimensions: ".display(&mut __fmt)
//   w.display(&mut __fmt)
//   "x".display(&mut __fmt)
//   h.display(&mut __fmt)
//   format.end(&mut __fmt)
// }
```

The contract is the `#lang("display")` trait in `core` — one method,
`display(self, out: *mut Buf)`, which writes into the buffer rather than
returning a string, so a struct of ten members costs ten appends and one
allocation. **Every interpolated value must implement it**, and a value that does
not is "no impl of `Display`" reported at the `{expr}` that has none.

A literal segment goes through the same call an embedded expression does: `str`
implements `Display` like any other type, so nothing in the desugaring treats
the pieces that were typed as text specially.

Reaching `core` happens by `#lang` tag — `format_start`, `format_end`, `display`
— never by name or path, so a replacement `core` supplies its own formatting
without a compiler change. There is no formatting *intrinsic*: what a value looks
like is a library question, and a compiler that answered it would leave a user's
own type with nowhere to.

### Format specifiers

A hole may end with a specifier after a `:` — `{x:?}`, `{n:>8}`, `{n:08}` — whose
grammar is in §1.5. **A specifier is spent at compile time.** It decides which
method the hole calls and which calls are written around it; nothing about it
reaches the program, there is no formatting object, and no value is ever handed
a description of the field it is being written into.

| hole | what it calls |
|---|---|
| `{x}` | `Display.display` — `#lang("display")` |
| `{x:?}` | `Debug.debug` — `#lang("debug")` |
| `{x:x}` | `lower_hex`, a method |
| `{x:X}` | `upper_hex`, a method |
| `{x:b}` | `binary`, a method |
| `{x:o}` | `octal`, a method |

`Debug` is `core`'s second formatting trait, one method
`debug(self: *Self, out: *mut Buf)`, and it writes what a value *is* rather than
what it shows: text quoted and escaped, a struct's members named, the variant an
enum holds. Every type has an impl of it — a concrete one where `core` wrote one
and a reflective one otherwise — so it is not a bound a program has to satisfy.

Width, fill and alignment are **not** the value's impl's business. Desugaring
records where the value's bytes begin (`#lang("format_mark")`) and pads what was
written once the value has written it (`#lang("format_pad")`), so a width works
for every `Display` there is, a user's own included, without that impl knowing
that specifiers exist. `+` is `#lang("format_plus")` and is applied the same way,
because whether a value wrote a sign of its own is answered by looking at what it
wrote.

A width counts **characters**, not bytes. Alignment defaults to left for every
type, and to right when `0` is written; Rust's default depends on whether the
value is a number, which it can decide because it decides inside each impl at run
time, where this is decided while the literal is lexed and nothing has a type yet.
`0` also puts the padding *after* the value's sign, which is the difference
between `{n:08}` and `{n:8}`.

**A radix is not a trait.** Only `Display` and `Debug` are: a base is a fact
about an integer's bits, nothing that is not an integer has one, and a trait for
it would have been an extension point for something that does not extend. The
four are ordinary methods on the integer families, which `core` writes once for
every width, and the hole calls the one its type character names — so `{s:x}` on
text is an error where it is written, naming the **specifier** rather than the
method the desugaring happened to produce. `usize` and
`isize` inherit them, as a `distinct` type inherits every inherent method.

A radix writes the **bits**: `{n:x}` of `-1` is every bit set, not a minus sign
and a one, because that is what a program asking to see a base is asking for. `#`
writes the prefix that names it (`0x`, `0b`, `0o`; `{n:#X}` writes `0x` with
uppercase digits, as Rust's does) inside the field, so a width counts it and `0`
pads after it. `#` on a hole with no radix is an error: Rust's `{x:#?}` is a
second `Debug` rather than a flag on this one, and there is no second `Debug`
here.

**A precision is not a trait either**, and for the same reason: `{x:.3}` asks a
number for three digits after the point and a text for its first three
characters, and a type that is neither has nothing to answer. It is a method on
the float types and on `str`, chosen in place of `display` rather than wrapped
around it — a width pads what was written, and a precision changes what gets
written, so it cannot be done afterwards. `{n:.3}` on an **integer** is an error
where it is written, which is a deliberate difference from Rust, where a
precision on an integer is ignored. A precision cannot be combined with a type
character: a radix has no fraction, and what `Debug` writes is the value's own
shape.

**A float's digits are C's; the decisions about them are not.** Producing the
decimal digits of a binary float exactly is Ryū or Grisu, and `snprintf` already
does it, so `core` asks C that one question and answers every other one itself:
how many digits to ask for, whether the answer reads back as the value handed
over (`strtod`, at rising precision), where the point belongs, and how an
exponent is spelled. What comes out is the shortest text that round-trips — `1`
for `1.0`, `0.1` for the double nearest a tenth — written positionally between
`1e-5` and `1e17` and in exponent form outside them, where the positional form
would be almost all zeroes. The three values that are not numbers are `NaN`,
`inf` and `-inf`.

`Display` is written **once, over a trait**: `core`'s `Float` names each float
type's width through an associated type (`Bits :: type`, the unsigned integer of
the same width), and `impl <T: Float> Display for T` covers `f16`, `f32` and
`f64` together. `f128` has impls of its own — its digits do not fit through an
`f64` — and writes the same shortest round-tripping text, found exactly by the
runtime.

## 6.12 Ranges

Range operators are always **explicit** about the upper endpoint. A bare `..`
(no `<` / `=`) denotes an *unbounded* end.

```
range_expr =
    expr '..<' expr     // half-open [a, b)
  | expr '..=' expr     // closed    [a, b]
  | expr '..'           // from a, unbounded above
  | '..<' expr          // up to b, exclusive
  | '..=' expr          // up to b, inclusive
  | '..'                // full / unbounded (also the pattern rest token)
```

```
0 ..< n        // 0, 1, ..., n-1
0 ..= n        // 0, 1, ..., n
lo ..          // lo, lo+1, ...        (unbounded)
```

A range is an ordinary value implementing `Iterator` (see
[10-loops-and-iteration.md](10-loops-and-iteration.md)), so it drives `for`
loops; the same syntax is used to slice (`s[lo..<hi]`, `s[lo..]`, `s[..<n]`,
`s[..]`) and to match numeric ranges (see
[07-patterns-and-matching.md](07-patterns-and-matching.md)). There is no bare
`a..b`; write `a..<b` or `a..=b`.

## 6.13 Operators as trait methods

Operators are **not** built into the compiler; each one is sugar for a call to a
method on a core-library trait. The trait the compiler reaches for is the one
carrying the matching `#lang(...)` directive (see
[09-directives-and-attributes.md](09-directives-and-attributes.md) §9.3). A type
supports an operator by implementing that trait — the same mechanism user code
uses to overload it. `int + int` and `Vec3 + Vec3` are the same construct: both
are `Add.add(a, b)`, differing only in which `impl` is selected.

### The registry

| Syntax | `#lang` tag | Trait | Method (illustrative signature) |
|--------|-------------|-------|----------------------------------|
| `a + b`   | `"add"`    | `Add`    | `add(self: Self, rhs: Rhs) -> Self.Output` |
| `a - b`   | `"sub"`    | `Sub`    | `sub(self, rhs) -> Output` |
| `a * b`   | `"mul"`    | `Mul`    | `mul(self, rhs) -> Output` |
| `a / b`   | `"div"`    | `Div`    | `div(self, rhs) -> Output` |
| `a % b`   | `"rem"`    | `Rem`    | `rem(self, rhs) -> Output` |
| `a & b`   | `"bitand"` | `BitAnd` | `bitand(self, rhs) -> Output` |
| `a \| b`  | `"bitor"`  | `BitOr`  | `bitor(self, rhs) -> Output` |
| `a ^ b`   | `"bitxor"` | `BitXor` | `bitxor(self, rhs) -> Output` |
| `a << b`  | `"shl"`    | `Shl`    | `shl(self, rhs) -> Output` |
| `a >> b`  | `"shr"`    | `Shr`    | `shr(self, rhs) -> Output` |
| `-a`      | `"neg"`    | `Neg`    | `neg(self: Self) -> Self.Output` |
| `~a`      | `"bitnot"` | `BitNot` | `bitnot(self: Self) -> Self.Output` |
| `a == b`, `a != b` | `"eq"`  | `Eq`  | `eq(self: Self, rhs: Self) -> bool` |
| `a < b`, `a <= b`, `a > b`, `a >= b` | `"ord"` | `Ord` | `cmp(self: Self, rhs: Self) -> Ordering` |
| `a[i]` (read)  | `"index"`     | `Index`    | `index(self: *Self, i: Idx) -> *Self.Output` |
| `a[i] = v` (write) | `"index_mut"` | `IndexMut` | `index_mut(self: *mut Self, i: Idx) -> *mut Self.Output` |

Compound assignment is deliberately **absent** from the table: `a += b` is not an
operator of its own but sugar for `a = a + b`, so it needs no `#lang` item and
inherits whatever `Add` the type has. A separate `AddAssign` would let `+=` and
`+` disagree for the same type, which is a difference no reader expects to have
to check.

Two supporting `#lang` enums round out the set: `Ordering` (`#lang("ordering")`,
`enum { less, equal, greater }`) is what `Ord.cmp` returns, and `Result` /
`Option` / `ControlFlow` back the `Try` operators (§6.3, see
[08-error-handling-and-defer.md](08-error-handling-and-defer.md)).

### Desugaring rules

Applied **after** parsing, to the operator tree §6.7 produced:

- Arithmetic, bitwise, and shift binaries lower directly to the method call:
  `a + b` ⇒ `Add.add(a, b)`, `a << b` ⇒ `Shl.shl(a, b)`, and so on.
- Prefix `-a` ⇒ `Neg.neg(a)`; prefix `~a` ⇒ `BitNot.bitnot(a)`.
- Equality: `a == b` ⇒ `Eq.eq(a, b)`; `a != b` ⇒ the negation of that `bool`.
- Ordering: all four relations go through one method, `Ord.cmp`, and test its
  `Ordering` result — `a < b` is "`cmp` answered `.less`", `a >= b` is "`cmp` did
  not answer `.less`", and so on. One `cmp` gives every ordering relation.
- The numeric core is the exception to those last two: `i32 == i32` and
  `i32 < i32` are the machine's own compare, and are *not* routed through a
  three-way `cmp` the hardware would only have to undo. `Eq` and `Ord` are what a
  **user** type is compared by.
- Indexing: `a[i]` in value position ⇒ `Index.index(&a, i).*`; `a[i]` as the
  place of an assignment ⇒ `IndexMut.index_mut(&mut a, i).*`.
  The **built-in sequences are the exception**, and it is a rule rather than a
  carve-out: `[]T`, `[]mut T` and `[N]T` implement `Index` and **not**
  `IndexMut`, so a write to one of them goes through `Index` too. A sequence's
  write permission is in its *type* — a `[]mut T` is writable through however
  immutably the binding holding it was declared (§2.3), and an array's elements
  belong to whatever holds the array — while `IndexMut`'s `self: *mut Self` asks
  for permission over the *container*, which is the right question for a user
  container and the wrong one for these. What the element pointer permits
  follows the receiver, which is the one thing the declared signature cannot
  say; it is the same gap `make.<[]T>(n)` has (§6.9).
  Both impls live in `core` and both members are `#intrinsic` (§6.4): there is
  no body to write, only a compiler operation to name. `a[i]` is therefore one
  construct for every type, with no special case in the compiler for what
  indexing *means*.
- Compound assignment: `a += b` ⇒ `a = a + b` (and likewise for `-=` `*=` `/=`
  `%=` and the bitwise/shift forms), so it dispatches through the same `Add` the
  plain `+` does.

### What is *not* a trait method

These stay built into the compiler and dispatch on nothing:

- `&&` / `and`, `||` / `or` — short-circuiting control flow on `bool` only.
- `!` / `not` — boolean negation on `bool` (bitwise complement is `~`, which
  *is* a trait via `BitNot`).
- `&` / `&mut` (address-of) and postfix `.*` (deref) — the built-in pointer
  operations; nest pointers are not a library type.
- `.?` / `.!` — driven by the `Try` **lang item** rather than by an operator
  trait in this table (§6.3, [08](08-error-handling-and-defer.md) §8.3).

### How a `+` reaches its implementation

Putting it together, when the compiler lowers `a + b`:

1. Parsing yields `Binary { op: Add, a, b }` — precedence/associativity only,
   no meaning yet.
2. Lowering rewrites it to a call to the `add` method of the trait tagged
   `#lang("add")`. The compiler finds that trait by its tag; the core library,
   not the compiler, decides what `Add` looks like.
3. Ordinary trait selection (see
   [04-namespaces-and-name-resolution.md](04-namespaces-and-name-resolution.md)
   §4.8) picks the `impl Add for typeof(a)` — a core-library impl for the numeric
   primitives, or a user `impl` for a user type. Missing impl ⇒ the same "no such
   method" error any absent trait method gives; there is no separate "cannot add"
   rule.

The payoff: operator overloading, the built-in numeric operators, and the core
library are one uniform system. Adding an operator to a new type is writing an
`impl`; the compiler needs no change, because the only thing it hard-codes is the
*tag → trait* lookup, and the tag is attached in the core library with `#lang`.

## 6.14 Compile-time control flow

`comptime` in front of a `for`, an `if` or a `match` makes the form run while the
program is compiled: the compiler decides which code exists, and only that code
is checked and compiled. `comptime` is a contextual keyword — it means this only
directly before `for`, `if` or `match`, so `comptime_assert` and a variable named
`comptime` are unaffected.

```nest
{ type_info } :: import <core/reflect>

Point :: struct { x: i32, y: i32, visible: bool }

sum_ints :: func (p: Point) -> i64 {
  let mut total: i64 := 0
  comptime for m in type_info.<Point>().members {
    comptime if m.name != "visible" {
      total = total + cast.<i64>(p.[m])
    }
  }
  return total
}
```

### `comptime for`

`comptime for pattern in sequence block` **unrolls**: the body is repeated once
per value of the sequence, in order, and each copy is type-checked on its own.
The loop variable is bound in each copy to a **constant**, so it may appear
wherever a constant may: an integer, `bool`, `char` or string in an array length
(`let a: [i]u8 := .{ 0; i }`) or another `comptime` form, and a `Member`, a
`Variant` or an array element in a `::` constant or any expression. Reflection
data is compile-time data (§12): `AT :: m.offset` inside the body is the
member's offset, a constant like any other.

The sequence is one of:

- a range `a..<b` or `a..=b` whose bounds are compile-time integers (a backwards
  range is empty);
- an array or slice constant, or an array literal;
- `type_info.<T>().members` or `type_info.<T>().variants` (§12), for any type
  `T`, a generic parameter included (see below).

A range bound or array may also need types (see below); such a loop is unrolled
once the program is typed.

The loop is a statement and has type `void`. `break` and `continue` in the body
refer to an enclosing run-time loop, not to the unrolled one.

### `comptime if` and `comptime match`

`comptime if cond block [else …]` evaluates `cond` while compiling; it must be a
`bool`. Only the chosen branch is part of the program: the others are never
resolved or type-checked, so they may name things that do not exist in this
configuration — except when the condition needs types, which is decided later
(see below). An `else if` after a `comptime if` is compile-time as well.

`comptime match value { arms }` chooses the first arm whose pattern matches. An
arm pattern is a literal, a payload-less variant (`.fast`), `_`, a name — bound
to the value as a constant — or an `|` of those; arms have no guards. When the
value needs types (below), a variant pattern may also bind its payload by name
(`.Array(n, elem)`, `.Small { n, k: kk }`, `_` for a part not wanted). The
names are constants, so they cannot be `mut`. A value no arm matches is a
compile error. As with `comptime if`, the arms not chosen are never checked.

Both forms are expressions: the value of the chosen branch is the value of the
form, and its type is that branch's type.

### What a `comptime` form can read

Conditions, scrutinees and sequences are evaluated from: literals; constants
(`::` bindings), including those of precompiled libraries and the variables of
enclosing `comptime for` loops; arithmetic, bitwise, comparison and logical
operators (`&&` and `||` short-circuit); array literals and indexing into them;
`.len()` of a string or array; payload-less enum variants; and a `Member`'s or
`Variant`'s `.name` and `.index`.

The build is readable this way through `core`'s target constants: `OS`, `ARCH`
and `PROFILE` (from `<core/target>`) are constants of the enums `Os`, `Arch` and
`Profile`, so `comptime match OS { .Windows => …, _ => … }` compiles only the arm
for the target being built.

A `comptime if` condition and a `comptime match` value may also read what
needs types: a `const` generic parameter, `size_of.<T>()`, `align_of.<T>()`,
`type_id.<T>()`, `type_info.<T>()` and its fields (`.size`, `.align`, …), the
layout half of a member's description (`m.offset`, `m.size`), and calls to
`#const` functions (§5.1), all of which may name generic type parameters. Such
a form is decided once the program is typed — inside a generic function, once
per instantiation, with the arguments it was instantiated with:

```nest
{ size_of } :: import <core/mem>

width :: func <T> () -> i32 {
  return comptime if size_of.<T>() <= 4 { 32 } else { 64 }
}

name :: func <const N: usize> () -> str {
  return comptime match N { 0 => "none", 1 => "one", _ => "many" }
}
```

Each instantiation compiles only the branch it chooses, and its body is checked
for that instantiation alone (see *Type-dependent bodies* below); a branch an
instantiation does not choose is never checked for it. A `comptime match`
decided this way need not be exhaustive; an instantiation whose value no arm
matches is a compile error. So a form whose every branch (or arm) diverges
diverges: a function may return from its arms alone. A run-time value anywhere
in the condition is an error, and so is a call to a function that is not
`#const`.

In such a `comptime match`, a name in an arm — the whole pattern, or a part of a
variant's payload — is a compile-time constant of the arm, bound in each
instantiation to the value it matched, as a `comptime for` variable is (below):
it may appear in a `comptime` form, an array length or a generic argument.
`.Ptr(inner)` binds `inner` to a `*TypeInfo` (§12), which a nested `comptime`
form may read through (`inner.size`, `inner.kind`).

A `comptime for` sequence may read the same things: a range bounded by a
`const` generic parameter, `size_of.<T>()`, `type_info.<T>().size`, a member's
layout or a `#const` call, or an array a `#const` function returns. Such a loop
is unrolled once the program is typed — inside a generic function, once per
instantiation:

```nest
{ size_of } :: import <core/mem>

sum_to :: func <const N: usize> () -> usize {
  let mut total: usize := 0
  comptime for i in 0..<N {
    let row: [i]u8 := .{ 1; i }
    total = total + row.len()
  }
  return total
}

zeroed_bytes :: func <T> () -> usize {
  let mut n: usize := 0
  comptime for _ in 0..<size_of.<T>() { n = n + 1 }
  return n
}
```

Its body is typed once, with the loop variable a `const` generic
parameter of the sequence's element type (so it must be valid for every value),
and each copy then has the variable bound to its value: it may appear in a
`comptime` form, an array length or a generic argument (`f.<i>()`), and a
nested `comptime if` or `comptime for` over it is decided per copy. The
sequence's elements must be integers, `bool`s, `char`s, or `Member`s or
`Variant`s (§12), and its type must be known where the loop is written (an
array literal names its type: `[2]usize { A, B }`). A local `::` item in such a
body cannot use the variable, as with any `const` generic parameter. `break`
and `continue` refer to an enclosing run-time loop, as above.

### Type-dependent bodies

A `comptime if`, `comptime match` or `comptime for` whose condition, value or
sequence needs types is **type-dependent**. Its body — the branches, the arms,
the loop body — is typed once, where it is written, and checked in each
instantiation that keeps it, against the concrete types of that instantiation;
a part an instantiation removes is not checked for it.

Inside such a body, a value whose type is a generic type parameter `T` (a
parameter or local of type `T`, or an element reached through a `*T` or `[]T`)
has an **opaque type**: a type of its own, distinct from every other type,
about which nothing is assumed while typing — not even `T`'s bounds. What the
body does with it is checked in each copy, against the type `T` stands for
there:

- an arithmetic, bitwise or comparison operator applies to it (§6.13). A copy
  whose type is a number, `bool`, `char` or pointer (or a `distinct` of one)
  uses the built-in operator, one whose type is any other the operator's trait
  (`Add`, `Eq`, `Ord`, …), which it must implement;
- a number literal may take its type — returned from a `-> T`, an operand
  beside it, an argument — and the type must then be a number of the literal's
  kind (an integer literal any number, a float literal a floating-point one);
- `cast.<U>(v)` requires the type to be a number, `bool`, `char` or pointer;
- a field access `v.x` (or `v.0`) reads the field of that name, through any
  pointers, as `.name` does (§6.3); it has an opaque type of its own until
  then, to which these rules apply in turn, and it may be assigned to where the
  value could be;
- a method call `v.name(…)` is looked up on the type as a method call on it
  would be: an inherent method first, then the method `name` of the one trait
  that declares it and that the type implements (several is an error — call it
  as `Trait.name(v)`), then for a `distinct` type the methods of the type it is
  distinct from, with `Self` in their parameters and result being the
  `distinct` type (§2.4). The receiver is borrowed or dereferenced to what the method's
  `self` takes, and each argument must have its parameter's type or widen to it
  (§3.1); an untyped number literal takes the parameter's type. Arguments
  passed by name bind to the found method's parameters of those names, and a
  defaulted parameter left out takes its default (§5.2). A method generic
  beyond its receiver takes the generic arguments the call gives
  (`v.name.<i32>(…)`), which must be one per generic parameter of the method,
  or else has them inferred from the arguments' types; a method whose result
  type depends on them must be given them. The result has an opaque type of
  its own;
- an associated type of the type's impl of a trait (other than an operator's
  `Output`) is an opaque type of its own, and the type must implement the
  trait;
- passed to a generic function, it instantiates the parameter it is passed for
  with the concrete type, which must satisfy that parameter's bounds;
- where another type `U` is expected — an operand beside a `U`, an assignment,
  an argument, a `return` — or a `U` is given where the opaque type is
  expected, the concrete type must be `U` or an integer type that widens to it
  (§3.1). Two different opaque types meeting as operands are checked the same
  way, the right one against the left.

Every other value whose type involves a generic type parameter is checked per
copy as well. A tuple, pointer, slice or array over `T` keeps its shape, with
opaque elements: `t.0` of a `(T, i32)` is opaque, `t.1` an `i32`. A value of a
generic type built over `T` — a `W.<T>`, an `Option.<T>` — keeps its type for
patterns and conversions, but its fields and methods are looked up in each
copy, on the concrete type, by the rules above: a method only one
instantiation has (an `impl W.<bool>`) may be called where that copy keeps the
body, and the field or method result is opaque until then. A method call that
passes a generic argument or an argument by name, leaves a defaulted parameter
out, or calls a method generic beyond its receiver is resolved generically
instead, as outside the body, when the method is found for every `T`.

A check that fails is a compile error reported at the expression, naming the
instantiation it fails for. Outside the body, generic code is typed as always,
with `T`'s bounds as its contract: the condition is checked once, and a value
leaving the body (the value of a branch or an arm) has its generic type again —
a value of `T` is a `T`, a `W.<T>` a `W.<T>`, a field the field's generic type
and a method result what the method returns generically. Each copy checks that
the value it keeps is of that type there (a method found per copy may return
something else), naming the instantiation if not. A value whose type has no
generic form (an associated type reached in the body) cannot leave it.

### Members of a generic parameter

`comptime for m in type_info.<T>().members` (or `.variants`) where `T` is a
generic parameter is a loop whose sequence needs types: each instantiation
unrolls it over the members of the type `T` stands for, with `m` bound to that
member's description — a constant, so `m.name`, `m.offset`, `m.size`,
`m.kind` and `m.attrs` may be read in a `comptime` form and at run time.

```nest
{ type_info } :: import <core/reflect>

equal :: func <T> (a: T, b: T) -> bool {
  comptime for m in type_info.<T>().members {
    if a.[m] != b.[m] { return false }
  }
  return true
}
```

The body is typed once, before the members are known. There, `v.[m]` has an
**opaque type** of its own — distinct from every other type and from the member
type of another loop variable — to which the rules of *Type-dependent bodies*
above apply; in each copy it is the concrete member type. Indexing a member
(`v.[m][i]`), or any other value whose type is known only per copy, is checked
in each copy like any `a[i]`: through the member type's `Index` (or `IndexMut`
for a write), an untyped integer index taking the type that impl's index has.

### Typed member access: `v.[m]`

Inside a `comptime for m in type_info.<T>().members`, `v.[m]` is the member `m`
of `v`, exactly as if its name had been written: `p.[m]` is `p.x` in one copy and
`p.visible` in another, with each one's own type. A tuple struct's members are
reached the same way (`p.[m]` is `p.0`). `m` must be such a loop variable;
anything else is an error. `v` may be a pointer to the value, which is
dereferenced as for `.name` (§6.3). When `T` is a generic parameter, `v.[m]`
has the opaque member type described above until each copy names the member;
`v` must then be a struct or tuple with a member of `m`'s name.
