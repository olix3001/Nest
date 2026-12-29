# Handoff

Living state of the multi-step overhaul requested on 2026-12-10. Update this
file after every step and commit it with the step (`docs: update handoff`).
Keep it current and short: what is done, what is next, what was decided.

## Workflow

- **Always use subagents (user requirement).** The session reading this file is
  the orchestrator: it does not implement steps itself. It spawns a subagent
  for every step / sub-step (implementation, fixes, docs) and only reviews,
  runs final checks, updates this file and merges. A fresh session resuming
  from this file must do the same.
- One subagent at a time (never parallel). `opus` for hard steps (GC,
  comptime, runtime), `sonnet` for mechanical ones (docs sweeps, renames).
  Give it this file plus the exact paths it needs; scope it to one sub-step.
  **Each subagent task must be finishable in under 200k tokens** (user,
  2026-12-12): split steps up front into small sub-steps (one mechanism or
  one feature slice each, with its tests); prefer more, smaller agents. If
  one runs long, tell it to wrap up and hand the rest to a fresh agent.
- Subagents may be blocked from editing HANDOFF.md; the orchestrator applies
  the update from the agent's report.
- **Version control is jj (colocated with git), not plain git** (user,
  2026-12-29). Use `jj st` / `jj log` / `jj diff`, `jj commit -m`, `jj new`;
  a "branch" below means a jj bookmark (`jj bookmark set <name> -r @-`), and
  pushing is `jj git push --bookmark <name>`.
- Commits: plain conventional-commits title (`feat: ...`, `fix: ...`,
  `docs: ...`), **no body, no co-author trailer**. Small, as you go. One branch
  per step, merged into main when done. Don't push without asking (main is
  ahead of origin, unpushed).
- Docs (`docs/src/content/docs/**`) and spec (`spec/*.md`) change in the same
  commit as the feature. **Docs are for users, not a notepad for agents**
  (user, 2026-12-11): no design notes, plans or status pages in the docs —
  those live here and in code comments.
- **Test on Windows only, and only what a change can affect** (user,
  2026-12-11): the full suite takes too long. Run targeted subsets, e.g.
  `cargo test --release -p nestc --lib <filter>` (`lir::`, `sema::`,
  `codegen::llvm::tests::<name>`), with `NEST_GC_STRESS=1 NEST_GC_VERIFY=1` on
  the relevant tests for GC work. No full `just test` / `just test-gc-stress`
  unless the user asks; no Linux/Docker runs (CI covers Linux and macOS).
- Ask the user when uncertain; batch questions together.

## Environment (Windows dev machine)

- Git Bash: `export LLVM_SYS_211_PREFIX='C:\Users\olimi\Documents\software\llvm-21'`
  (full LLVM 21 dev build; `C:\Program Files\LLVM` is clang-only and unusable
  by llvm-sys). Rust nightly MSVC, VS 2026, `just`, `clang` 21; no `cc` on PATH.
- nestc links `LLVM-C.dll` (`build.rs::link_llvm_dll` copies it next to
  `nestc.exe`); C compiler `CC` → `cc` → `clang`, archiver `AR` → `ar` →
  `llvm-ar`; program link driver `clang -rtlib=compiler-rt`.
- `nest_runtime.c` has Windows stand-ins (stack limit, environ, dir listing,
  binary stdio, pipe/setenv/poll via WSAPoll; fork/waitpid → ENOSYS).
- Baseline (2026-12-11, main after step 3): nestc 876 pass / 1 ignored
  (`many_units_…`: no `ld -r` on COFF), nest-lsp 41/41, `just test-core`
  passes, test-std 37/37 + http_json 1/1, test-twig 23/23, twig bootstraps
  and builds itself, all examples run.
- Windows notes: `nest_runtime.c` provides `nest_read`/`nest_write`, no-inherit
  `pipe`, `setenv`/`unsetenv`, `nest_spawn`/`nest_wait` (CreateProcessW) and
  `WSAStartup` in `nest_init`; `std/os/libc.nest` splits declarations per
  target with `#when`; linked programs end in `.exe`; shared definitions get
  COMDATs on COFF (`coff_comdats`); the x86_64 Windows C ABI is `Win64` in
  `codegen/llvm/unit.rs`. A missing program is a spawn error on Windows
  rather than status 127 (open question to the user).
- Windows gaps: no `ld -r` (codegen-units>1 `--emit obj`); file paths use
  narrow ANSI CRT calls (non-ASCII paths not UTF-8 correct); empty env value
  removes the variable; `.bat`/`.cmd` not spawnable; self-rebuilt twig leaves
  `twig.exe.old`; `i128` return from user `extern("c")` refused on Win64;
  aarch64 Windows untested. Not Windows-specific: `--up-to-date` ignores a
  rebuilt compiler, so stale `.nlib`s survive a nestc change.

## Resume here (2026-12-11)

Steps 1 and 3 are done (3 merged 2026-12-11). Now: **step 4 (comptime) on
branch `step-4`** (pushed to origin as `step-4`; 4a–4c done) — user wants it fully finished, merged and **pushed to
origin main**; then, usage permitting, the Windows gaps. Step 2a (f128
builtins in Nest) is parked uncommitted-quality on `wip/2a-f128` (b9ba99f:
`lir/soft_float.rs`, `core/rt/binary128.nest`, formatter in
`core/fmt/float.nest`; was mid differential testing against the C version,
C file and build plumbing not yet removed).

Deferred by the user (future, not now): **1f moving nursery** — a first,
untested cut is parked on branch `wip/1f-nursery` (5baef9c, 504047d); and
**mature-space compaction**; **1h (performance)** — nice to have, not
required (user, 2026-12-11). No Boehm benchmark is needed.

Old WIP that can be dropped: branches `gc-1e`, `wip/1e-collector`,
`git stash@{0}`.

## The collector as built (1b–1e)

- **Descriptors** (`nestc/src/lir/gc_desc.rs`, format in its header): every
  `New`/`Make` gets a `[N]u32` global (`_ND<n>`) as first arg →
  `Allocator.alloc(self, desc: *Desc, size, align)`; `Desc { size, flags, n }`
  in `core/mem/alloc.nest`.
- **Roots**: shadow stack lowered from LIR live sets
  (`lir/safepoint.rs` → `FunctionAttrs.frame`; `codegen/llvm/roots.rs`): frame
  `{prev, map, slots}` pushed on `nest_gc_top`, register roots spilled before
  each call safepoint and reloaded after, frame maps deduped as `gc.map.N`.
  Statics: per-package `_NEroots.<package>` tables, linked list `_NEroots`
  defined by the program (`entry::define_gc`). Plus the `gc_leak` set. Known
  gap: memory roots stay listed after they die (collector tolerates it).
- **Barrier** (`lir/barrier.rs`, `unit.rs::barrier`): `_NEbarrier(slot,
  bytes)` after heap stores of references, elided for stores into an object
  allocated in the same block with no safepoint since (so objects allocated
  outside a nursery must start dirty — they do).
- **Modes**: `-C gc=precise|none` (`common/options.rs`, in `.nlib`). `--no-std`
  programs default to `none`, libraries to `precise`; a precise build refuses a
  `none` library except the one claiming `#lang("collector")`.
- **Collector** (`packages/core/gc/`): non-moving mark-sweep. 16-byte header
  (descriptor, count); 32 KiB blocks per size class (31 classes ≤ 8 KiB) with
  object-start + mark bitmaps; large objects on their own blocks; address hash
  table → owner for interior pointers; pages from 1 MiB mmap/VirtualAlloc
  chunks. Trigger: allocated-since ≥ survived (min 8 MiB) or `gc_collect()`.
  `free` is a hint. Env: `NEST_GC_POISON`, `NEST_GC_VERIFY`,
  `NEST_GC_STRESS=<n>`. One dirty flag per block (set on alloc / by barrier,
  cleared by sweep; unread until a nursery exists). The collector's directory
  gets no frames/barriers and may not allocate (sema check). Its C page source
  is a `core.gc.Floor` of `*extern("c")` fn pointers installed by
  `core.gc.gc_install(...)` from `std/rt/alloc.nest::install_collector()`.
  Boehm and `NEST_NO_GC` are gone everywhere.
- **C boundary today**: addresses handed to C are not roots, so std keeps C
  strings in slices until the call (`std/os/sys.nest` `nul_terminated` /
  `cstr_at`); escape analysis moves a slice to the heap when `&s[i]` escapes,
  so such addresses are read out of the slice.

## 1g: `Pin` and the FFI lint (done, merged)

Done (6bc76c0..7fbc0a2): `core/mem/pin.nest` (`pin(p) -> Pin.<T>` with
`release`/`c_ptr`/`get`, counted, pins are roots), `gc_pin(p: *T)` permanent,
`_NEpin`/`_NEunpin` + `gc_unpin` intrinsic, `Allocator.pin/unpin`, collector
pin table + per-block `PINNED` word, `c.from_ptr_unpinned`, `c.to_cstr` returns
`Pin.<c.char>`; lint `nestc/src/sema/ffi.rs` (error: managed ref in an
`extern("c")` signature; warning: `c.from_ptr` / `transmute` of a managed ref);
std migrated (sys/process/net/http/write/float), spec §11 + §6.4.1, docs
c-ffi.md (`c.null()` and Pinning), memory.md, allocator.md.

Follow-ups (cf55337..78d5c34): `new_pinned` returns `PinMut.<T>`,
`make_pinned.<T>(n)` returns `PinSlice.<T>` (`release`/`c_ptr`/`get`|`slice`);
`c.to_cstr` keeps returning a `Pin`; `Allocator.pin`/`unpin` have no-op trait
defaults (their forwarding slots just return when an impl leaves them out).
Known gaps (not planned now): `*T` in a `#c_vararg` tail and C fn-pointer
types outside `extern("c")` signatures are not linted.

## GC stress speed

`NEST_GC_STRESS=1` on allocation-heavy tests takes minutes: `collects.nest`
does 4M allocations at ~125 µs per collection of a tiny heap. The 1g
stress hook in `codegen/llvm/tests.rs` caps it (`run_heavy_on_host_in`,
every 1000th allocation for collects/leak/pin). Even so `leak.nest` takes
~80 s under `NEST_GC_STRESS=1 NEST_GC_VERIFY=1` (~800 collections). Profiling and
speeding up collections (cost should follow live data, not heap size) is
still wanted, but later — with 1h unless the user says otherwise.

## 1h: performance (deferred, future)

`nogc` call-graph analysis to drop safepoints/frames, shared frame maps,
possibly inlining the barrier (`lir/safepoint.rs`, `codegen/llvm/roots.rs`).
Measure against the current main, not Boehm. Statepoints per target remain a
future option.

## Step 4 progress

- **4a done** (2eac910, 6cd8e30, 3f2c1b6): `comptime for/if/match` and
  `v.[m]` replace `#comptime for`. Expanded during **name resolution**
  (`sema/resolve/comptime.rs`, evaluator `CtValue`): a `comptime for` body is
  re-parsed from its saved tokens per value; dead parts are emptied
  (`discard`, inference scans the arena for funcs); surviving parts collected
  via `collect::collect_fragment` (`{comptime#N}` namespaces). Iterates const
  ranges, const arrays, `type_info.<Named>().members/.variants`. Editors +
  LSP done; bump `rev` in `editors/zed/extension.toml` after push.
  Gaps: generic `T`/const-generic dependence refused ("not supported yet");
  member loop var is a runtime `let` (needs comptime heap); no `size_of`,
  calls, `#const` fns, `.nlib` constants/types in the evaluator; `#when` and
  local `import` inside re-parsed copies; local `::` func in an unrolled body
  can't use the loop constant. Pre-existing bugs seen: item-level
  `X :: [3]i32 {…}` needs parens; `i64 + tuple_struct.0` (i32) reaches LLVM
  verifier; untyped `M :: Mode.slow` fails.
- **4b done** (2ac2f15): `#when` goes after `::` (`f :: #when(c) func`,
  `X: T :: #when(c) v`, `A :: #when(c) T`, extern members). Prefix `#when`
  and `#when` on a body binding are parse errors; false removes the
  declaration (`sema/when.rs`); exclusive same-named pairs work; std
  migrated. Editors still accept the prefix form.
- **4c done** (2a4392b): reflection data is compile-time.
  `ir/reflect.rs::Describer` builds `TypeInfo` as a `ConstValue` for both
  `ConstEval` (`type_info`/`type_id`) and lowering (old builders deleted).
  Comptime heap = `ConstValue::TypeInfo(Ty)` / `Frozen{value, ty}`, rodata,
  dereferenceable while compiling. The `comptime for` variable is always a
  `#comptime` constant (`AT :: m.offset`, `m.attrs` work). Resolve-time
  evaluator reads `.nlib` constants and `type_info` members/variants via
  `session.decls`, and core's `OS`/`ARCH`/`PROFILE` (payload-less variant
  constants now fold in `infer::const_operand`). Calls, `size_of`, member
  layout are refused in `comptime` forms with a reason. Two evaluators on
  purpose: `CtValue` (resolve, decides what code exists) and `ConstEval`
  (typed/layout). Gaps: `[m.size]u8` (lengths folded in inference); no
  member-type reflection (no `typeof`); std still uses a run-time
  `OS.match`; no feature flags; `test` not a constant. Stale `.nlib`s need a
  rebuild (no recorded `OS`). Full suite / nest-lsp / core+std suites not
  run after 4c.
- **4d design (user, 2026-12-11): staged generic typing, not re-analysis.**
  Generics stay typed once (`infer`) and `.nlib` stays source-free. Type
  dependent comptime bodies are typed generically and expanded/pruned on IR
  in `ir/mono.rs` with `ConstEval` + `ty_frames`. Stages: **4d.1**
  `comptime if`/`match` on const generics, `size_of.<T>()`,
  `type_info.<T>().size`, `#const` calls; **4d.2** `comptime for` over ranges
  bounded by const generics (loop var = fresh const generic, unrolled in
  mono); **4d.3** members/variants loops over generic `T` with `v.[m]`: an
  opaque member type (e.g. `Ty::MemberOf`) whose **operators, methods and
  type are resolved per copy** (user requirement: `v.[m]` must work with
  operators and be usable as a type, e.g. passed on to another
  `type_info`), i.e. deferred checks re-run per instantiation in mono.
- **4d.1 done** (4dd5bab): `comptime if`/`match` whose condition needs
  types (const generics, `size_of`/`align_of`/`type_id`/`type_info.<T>()`
  fields, `m.offset`, `#const` calls) is kept by resolution
  (`classify`/`defer`, marker `ir::ComptimeBranch`, persisted, `.nlib`
  FORMAT 26), typed generically, checked as a constant expression in
  `check::constness`, skipped by exhaustiveness, decided in
  `mono::decide_comptime` (`Decider`: `ConstEval` after `Cloner`, before
  `rewrite`). Works across `.nlib`. Fixed: library const-generic params
  (`ParamDecl.const_ty`). `TypeId.eq` is `#const`. Gaps: every deferred
  branch is typed and the function must return on all paths; a name arm
  binds a run-time `let`; trait associated consts via bounds refused;
  generic args can't be const expressions (`f.<N - 1>` doesn't parse).
  Notes for 4d.2: unroll in `Decider`, lower body once with the loop var as
  a fresh `ConstParam`, re-clone per value with `Subst.consts`; resolve hook
  is `unroll`/`sequence`; `[i]u8` needs `Const::Param` for the synthetic
  param. 4d.3: `member_types()` in mono; `v.[m]` deferred node following the
  `ComptimeBranch` pattern (bump FORMAT).
- **4d.2 done** (3ae4604): `comptime for` whose sequence needs types
  (const-generic bounds, `size_of`/`type_info.<T>().size`, `m.size`,
  `#const` calls, arrays from `#const` fns) is kept by resolution
  (`defer_loop`; loop var = synthetic `DefKind::ConstParam`), typed once
  (infer `For` arm), lowered to `If{cond: seq, then: body}` marked
  `ir::ComptimeLoop{param}` (persisted, FORMAT 27); `mono::Decider::unroll`
  clones the body per value (`Subst.consts`), deciding nested forms per
  copy. Var works in `comptime if/match`, `[i]u8`, `f.<i>()`, nested loops,
  closures; cap 65,536 copies. Gaps: scalar elements only; sequence type must
  be known; local `::` items can't use the var; members over generic `T`
  refused (`GENERIC_MEMBERS`). 4d.3 needs a const-value IR expr for
  non-scalar substitution (`Cloner::const_lit`), a deferred `v.[m]` node with
  opaque `Ty::MemberOf`, and ops/methods re-solved per copy in mono (like
  `Dispatch::Generic` in `rewrite`).
- **4d.3 done** (05d514a): `comptime for m in type_info.<T>().members` /
  `.variants` over a generic `T`. `v.[m]` is an index node marked
  `MemberSelect`, inferred as opaque `Ty::MemberOf{base, param}`, lowered to
  a nameless `Field` marked `ir::MemberPick`. Obligations on it are assumed
  (operators `Output = Self`; bounds saved as `ir::DeferredBounds`; meetings
  with known types get a cast + `ir::DeferredCoerce`); methods resolve to the
  unique trait declaring the name. Mono `unroll` substitutes member types
  (`Subst.members`), names fields (`Picker`), carries `m` as a `ConstValue`
  on its `ConstParam`; `Rewriter` checks per copy (operators → trait calls on
  non-primitives, bounds, coercions, casts, `per_copy`), errors name the
  instantiation. Fixed: generic `<T: Add/Eq>` operators on user types
  crashed codegen. FORMAT 28. Gaps: `v.[m].x`, inherent methods,
  non-operator assoc types, `v.[m] + w.[n]`, `!v.[m]`, no `typeof`, `str ==`
  not `#const`, `Kind` has no `Eq`. Notes for 4e: `ConstParam` with a
  `ConstValue` in meta already flows to LIR; struct-const mangling/dedup
  (`push_const`, instantiation key) still open.
- **4d.3 follow-up done** (a3bc31e): `v.[m].x` (nested, writes through
  pointers), inherent/trait/intrinsic methods on `v.[m]` (`ir::MemberCall`,
  `.len()`), unary ops, `a.[m] * b.[n]`; `Ty::MemberOf.path`
  (`MemberStep::{Field, Method, Param, Assoc}`; literal args take the
  method's parameter type), FORMAT 29. Mono `Fixer` runs once after
  `decider.visit_function` (dead arms not checked). Gaps: `v.[m][i]`
  refused; generic methods / named args / default params on members;
  `v.[m] + 1.5` doesn't check literal kind vs member type; no `typeof`,
  `str ==` not `#const`, `Kind` has no `Eq`. Pre-existing warning: unused
  `Decls` import in `sema/tests.rs`.
- **4d.4a done** (453868c): type-dependent comptime bodies checked per
  instantiation. `Ty::MemberOf` → `Ty::Deferred{base, member: Option<DefId>,
  path}` (`None` = value of a generic param type); `Inferer.per_copy`,
  `per_copy_ty`, `try_per_copy`, `leave_per_copy` in infer; mono
  `member_of`/`walk_steps`, `Mono.fix`; dropped arms unchecked, return-only
  from arms OK; match payloads (`.Array(n, elem)`, `.Ptr(inner)`, name arms)
  are per-copy `ConstParam`s (`bind_constants`). FORMAT 30. Gaps (small,
  one agent): (1) `Self`-returning methods inherited by a `distinct` don't
  re-wrap the result (`PerCopy::method`/`Fixer::call`); (2)
  `leave_per_copy` only reverts `T`/`*T`/`[]T`, so e.g. a `Vec.<T>` or a
  field/method result leaving a body stays deferred; (3) only values of
  param type (behind ptr/slice) are opaque, `Vec.<T>` values use normal
  generic lookup (deliberate; user informed); (4) `v[i]`/`v.[m][i]` on
  deferred values, generic methods/named/default args on opaque receivers;
  (5) record payloads `.V { a }` and `mut` names refused in deferred arms,
  deref of a field of a `ConstParam` not constant; (6)
  `resolve/comptime.rs` not rustfmt-clean.
- **4d.4a gaps done** (38e010e): all generic-typed values per copy in
  bodies. Named generics over `T` (`W.<T>`, `Option.<T>`, `Vec.<T>`) keep
  their structural type (patterns, coercions work) but fields/methods are
  looked up per copy; tuples/ptrs/slices/arrays keep shape with opaque
  elements; operators/`for` on a `Vec.<T>` value pick the impl generically.
  `leave_per_copy` gives leaving values their generic form
  (`generic_form`/`generic_step`/`generic_method_sig`); distinct `Self`
  rebound (`rebind_ty` pub(crate)); record payloads in deferred arms; `mut`
  payloads a clear error. Guard test
  `generic_code_outside_comptime_bodies_is_typed_as_before`; nest-lsp
  41/41. Regression fixed (f99010b): inside bodies, calls on a named
  generic receiver that resolve generically and need generic args, named
  or default args or own type params take the old generic path
  (`call_wants_generic_lookup`); record payloads now bind by name in
  every `match` (`PayloadOrder` meta, FORMAT 31; it was a pre-existing
  run-time bug too). Gaps: per-copy-only methods and opaque `T`/`v.[m]`
  receivers still refuse named/default/generic args; `v[i]`/`v.[m][i]` on
  opaque values; mono doesn't re-check leaving values vs generic form;
  unknown field names in record variant patterns not checked.
- **Merge point (user, 2026-12-12):** once the per-copy regression fix
  lands (basic comptime done), merge `step-4` into main and **push origin
  main**, then **stop** (user: don't start 4d.4b until told); 4d.4b+ goes
  on a new branch from main later. Done 2026-12-12 (pre-merge: core,
  std 37/37 + 1/1, twig 23/23 pass on Windows).
- **4d.4 (user, 2026-12-12), next after the follow-up, before 4e:**
  - **Trait generic parameters** `<trait Tr>` (a new parameter kind like
    `<const N: usize>`), functions, then structs/enums/impls (4d.4b.2). Usable in
    bounds (`<trait Tr, T: Tr>`) and `dyn Tr`; a bound on a parameter
    trait is assumed generically and checked per instantiation
    (`DeferredBounds`-style); mono substitutes it; mangling, `.nlib`,
    editors. (User rejected `type_id.<dyn Tr>()`, trait names as values
    and string names as alternatives.)
  - Reflection queries as `#const` core fns with real signatures:
    `TypeInfo.implements.<trait Tr>()`, `.has_member("x")`,
    `.member("x") -> Member` used as `v.[type_info.<T>().member("x")]`,
    `trait_info.<trait Tr>() -> *TraitInfo` (name, generic params,
    supertraits, methods: name/receiver/param+return `TypeInfo`/has
    default, assoc types and consts, object-safe; no implementor list).
    Work on generic `T` and on `v.[m]` types (per copy).
  - **Member types `T.[m]` (user, 2026-12-12, part of 4d.4d):** in type
    position, the type of member `m` (a comptime `Member`) of `T`:
    `Vec.<T.[m]>`, `let x: T.[m]`, `type_info.<T.[m]>()`,
    `P.[type_info.<P>().member("x")]`. On a generic `T` it is the
    `Ty::Deferred{base: T, member: m}` that `v.[m]` has (resolved per copy);
    on a concrete type it folds to the field's type. A general
    `typeof(expr)` is deferred (maybe later).
  - **Uniform rule (user, 2026-12-12), no special cases:** everything
    inside a type-dependent comptime body (`comptime if/match/for` kept for
    mono) is **checked per instantiation**. Values whose types involve
    generic params are opaque there (generalize the 4d.3 `MemberOf`
    deferral to `Ty::Param` and anything derived: fields, methods,
    operators, calls, coercions), typed without assumptions and checked in
    each copy; dropped arms/branches are never checked; the "must return
    on all paths across every arm" gap goes away. Nothing is assumed
    while typing, not even after `….implements.<Tr>()`: `v.show()` is just
    checked in the copies where that branch survived (user: no special
    case for `implements` either).
    Payload bindings of type-dependent matches (`.Ptr(inner)`,
    `.Array(n, elem)`) are compile-time constants (nested comptime forms,
    `[n]u8`). Stays IR-based (typed once, mono checks; `.nlib`
    source-free). Errors name the instantiation.
  - **Agent split (user-approved, 2026-12-12):** 4d.4a per-copy checking
    (done; gaps listed under 4d.4a) → 4d.4b
    `<trait Tr>` params end to end (parse, resolve, infer, mono, mangling,
    `.nlib`, editors; split 4d.4b.1 functions, 4d.4b.2 trait params on
    structs/enums/impls (user, 2026-12-12: now, not with 4e), 4d.4b.3
    `.nlib` + editors + docs grammar copy
    `docs/src/nest/nest.tmLanguage.json`) → **4d.4a gaps (user,
    2026-12-12: after 4d.4b fully done)**: named/default/generic args
    on per-copy-only methods and opaque receivers, `v[i]`/`v.[m][i]` on
    opaque values, mono re-check of leaving values vs generic form,
    unknown field names in record variant patterns, plus `v.[m] + 1.5`
    literal kind check and `Kind: Eq` → 4d.4c `str ==` `#const` + `ti :: type_info.<T>()`
    local constant → 4d.4d `implements`/`has_member`/`member` on
    `TypeInfo` + `trait_info.<Tr>()`. (4c may be merged into 4d.)
  - **LSP later (user, 2026-12-12):** first make everything work and
    compile; LSP support inside comptime bodies (and LSP-only special cases
    like offering `Tr`'s methods after `implements.<Tr>()`) comes after.
    It matters to the user, so don't design it out.
  - `ti :: type_info.<T>()` usable as a local constant (also in generics).
  - Needs `str ==` `#const`.
- **4d.4b merged and pushed** (2026-12-12, main 711c307; core, std 37/37 +
  1/1, twig 23/23 pass). Next: the 4d.4a gaps on a new branch from main,
  then 4d.4c. Open trait gaps (4d.4b.1/b.2 entries) not scheduled yet.
- **4d.4b.1 done** (be72e95, branch `step-4d4`): `<trait Tr>` on functions.
  `DefKind::TraitParam`, `GenericArg::Trait` in `Instantiation`, passed
  explicitly (`f.<Show, i32>(x)`, never inferred); a fn with a trait param
  is typed wholly per copy (`cx.per_copy`); `Subst.traits`/`subst_trait`
  (also in `Ty::Dyn`, `DeferredBounds`, nested instantiations);
  `Mono.passed_traits` breaks method-name ties; mangling `T<path>E`;
  unprovable bounds → `DeferredBound`, `DynCast` bound checked per copy.
  Errors: trait param as type/value, non-trait arg, missing trait arg, on
  types/impls ("functions only"). Gaps: method calls on `*dyn Tr` with a
  param trait fail (dyn receivers not per-copy); per-copy calls go by
  method name, not trait membership; dyn-coercion bound error says "this
  call needs"; no `Tr.method(x)`, assoc types/consts via trait param;
  `.nlib` notes: persist `DefKind::TraitParam`
  (`metadata.rs` ~512, next to `ConstParam`), `GenericArg::Trait`, bounds
  naming trait-param defs; FORMAT 31 → bump.
- **4d.4b.2 done** (5511a46): `<trait Tr>` on structs/enums/impls. A trait
  arg in a type's args is the trait's own `Ty::Nominal{def: trait, args: []}`
  (identity, unification, impl matching, display, reflection names, layout,
  mangling come free); inside an impl `Nominal{TraitParam}` solves like a
  type param; every subst maps `Dyn{TraitParam}` (`trait_of_arg`). Methods of
  `impl <trait Tr>` typed per copy; dyn method calls on a param trait work
  (`PerCopy::method` on `Dyn` → `Dispatch::Virtual`). New: too many generic
  args on a struct/enum is an error (was silently accepted). Gaps: `for d in
  arr` over `[N]*dyn Tr` in a generic impl → "no method `into_iter`";
  `Vec.<*dyn Tr>` and `Registry.<Show>.new()` untested; dyn calls only
  reach the trait's own methods (no supertraits, no generic methods); no
  trait-arg inference from struct literals. Pre-existing bug: `let m: E :=
  .Some(&n)` with a `*dyn Show` payload casts the whole enum → segfault.
  `.nlib` notes for 4d.4b.3: trait args in `Ty` serialize already; persist
  `DefKind::TraitParam`, `GenericArg::Trait`, trait params in impl and type
  generics (`decl.rs` `type_param_defs`/`func_generic_param_defs`), the
  per-copy marking of `impl <trait Tr>` methods (now from AST in
  `infer_file`).
- **4d.4b.3 done** (98df98e, 69ede3f): trait params across `.nlib` (serde
  derives cover them, FORMAT 32; per-copy facts already in IR); fixed mono
  tie-break ignoring a type's trait arg (`Mono::traits_passed`); docs
  metadata JSON `"trait": true`; tree-sitter `generic_parameter` +
  corpus, vscode `generic-parameter` rule, docs grammar copy identical.
  No source formatter exists (`parser/fmt.rs` is format specifiers).
  Gaps: display names short for fn trait args, qualified for type trait
  args; library tests don't link a real `.nlib` program.
- **4d.4a gaps, part 1 done** (branch `step-4d4-gaps`, 475d516..6b84dce):
  unknown fields in record variant patterns reported everywhere;
  `impl Eq for Kind` (`#const`, by carried type ids) + `const_eval` folds a
  path-named payload-less variant; `v.[m] + 1.5` already checked (tests
  added); `v[i]`/`v.[m][i]` per copy (`MemberCall` `index`/`index_mut`,
  `Fixer::builtin_index`, user `Index` via per-copy lookup); `Decider::decide`
  checks values leaving a comptime form against the substituted generic
  type. Left: **gap 1** named/default/generic args on per-copy calls (plan:
  `names`/`targs` on `ir::MemberCall` + FORMAT bump, reorder in
  `Fixer::call` by `linked.get(target).params`, defaults from
  `DefaultValue` meta, own generics through `PerCopy::method`); an inherent
  `index` method beats an `Index` impl per copy; diagnostics in `infer.rs`
  with runs of spaces (line-continuation leftovers, e.g. ~2203, ~9824).
- **4d.4a gaps all done** (27aaeeb..2aa0916; merged + pushed 2026-12-12):
  named/default/generic args on per-copy calls (`ir::MemberCall`
  `names`/`targs`/`indexing`, `MemberStep::Method(Symbol, Vec<Ty>)`,
  `Fixer::bind_args`/`instantiate`, FORMAT 34, works across `.nlib`);
  per-copy `v[i]` uses the `Index`/`IndexMut` lang trait; space runs in
  diagnostics fixed; no test-build warnings. Pre-merge: generic 56, trait
  57, per_copy 13, nest-lsp 41, core, std 37/37 + 1/1, twig 23/23 pass.
  Leftovers: omitted `#caller_location` default in a per-copy call is an
  error; `const` own generics on per-copy methods refused; positional
  untyped literal to an own-generic param not range-checked; defaults
  mentioning impl generics not substituted; `generic_step` ignores written
  generic args; untyped literal in written `v.index(5)` prefers the
  `Index` param type. Open trait gaps (4d.4b.1/b.2 entries) still
  unscheduled. Not rustfmt-clean (pre-existing): `const_eval.rs`,
  `reflect.rs`, `codegen/llvm/mod.rs`, `parser/expr.rs`, `parser/tests.rs`,
  `sema/collect.rs`, `sema/tests.rs`.
- **Stopped here (user, 2026-12-12).** Next when told: 4d.4c (`str ==`
  `#const`, `ti :: type_info.<T>()` local constant; may fold into 4d.4d).
- **4f (user, 2026-12-11):** `#const func` may return custom structs holding
  comptime-heap data (slices/arrays built during evaluation, `TypeInfo`,
  `Member`), frozen into rodata, so const-generated tables can be `::`
  constants. Proposed to keep the `#const func` name (callable at run time
  too, like Rust `const fn`) and maybe add a compile-time-only `comptime
  func` later. User: keep `#const func` for now (may change later).
- **4g (user, 2026-12-11):** after step 4, a **full docs section on comptime
  and const** (`::` constants, `#const func`, `comptime for/if/match`,
  `v.[m]`, reflection/`type_info`, const generics, `#when`), user-facing only.
- **Next: 4d** per-instantiation expansion (old plan text, superseded above): expand type-dependent comptime
  forms (generic `T`, `size_of`, `#const` calls, `m.offset`) in mono, using
  `ConstEval` (substitutes `T` via `ty_frames`) + `Describer`, re-parsing
  copies from saved tokens like `unroll`; keep the resolve-time path for
  type-independent forms. Then 4e const generics over structs/enums
  (spec §5), then std users (serialize, fmt, `OS.match`) to comptime. Then
  merge `step-4` into main and push origin main.

## Plan and status

| # | Step | Status |
|---|------|--------|
| 1 | Precise GC replacing Boehm (written in Nest), `Pin` for C, warn/error on unpinned managed pointers to C. | 1a–1e, 1g done. 1f (moving nursery), 1h (performance) and compaction deferred. |
| 2 | Move `nestc/runtime/nest_builtins.c` into Nest; C runtime is a bare minimum. | pending |
| 3 | Windows support: the whole language (nestc, std, twig, suites, examples). Gaps under "Environment". | done (2026-12-11); only `ld -r` missing. |
| 4 | Comptime/reflection + `#when` placement. | 4a–4d.4b + 4d.4a gaps done; next 4d.4c/4d.4d (reflection queries), 4e pending (see Step 4 progress) |
| 5 | Spec ↔ implementation compliance audit. | pending |
| 6 | Review `packages/core` and `packages/std` for reorganization (no new features except `Pin`). | pending |
| 7 | twig: git dependencies + `nest.lock`, workspaces, package sources under `src/`, full `nest.toml` docs page. Needs step 3. | designed (see Decisions) |
| 8 | **Last, after everything else** (user): Rust-style numeric intrinsics as methods on integers and floats — `trailing_zeros`, `leading_zeros`, `count_ones`, `rotate_left/right`, `swap_bytes`, `checked_*`/`wrapping_*`/`saturating_*`/`overflowing_*`, `pow`, `abs`, `signum`, `min`/`max`/`clamp`, float `sqrt`/`floor`/`ceil`/`round`/`trunc`/`abs`/`mul_add`/`is_nan`/…, lowered to LLVM intrinsics; then move existing helpers doing the same (e.g. hand-rolled bit counting in `packages/core/gc/`, `core`/`std` math) onto them. Don't do it earlier — work around it. | pending |

## Decisions

- GC: precise shadow stack (not LLVM statepoints: no stack walker, works on
  wasm32); statics as roots; collector in Nest compiled `gc=none` plus a tiny
  C page source; only the custom collector and `-C gc=none` exist (no Boehm).
  Empty slices may lose pointer identity. Runtime is single-threaded.
- Step 4 (comptime), between C++26 reflection and Zig comptime, **no
  quoting/codegen** (future):
  - `comptime for` / `comptime if` / `comptime match`, replacing the
    parser-level `#comptime for` (`parse_comptime_for` in
    `nestc/src/parser/expr.rs`). Expanded per instantiation during
    monomorphization; bodies type-checked per copy, dead branches never checked.
  - Typed member access in an unrolled loop: `v.[m]` (`m` a comptime `Member`).
  - `comptime for` iterates const ranges (any const bounds), const
    arrays/slices, `type_info.<T>().members` / `.variants`; tuples of types later.
  - Const generics extended to structs and enums (structural equality: ints,
    bool, char, enums, structs/tuples/arrays of those, `str` by content, floats
    by bit pattern); any compile-time constant may be a generic argument.
    Rewrite spec §5. If this proves hard, stop and propose alternatives.
  - const_eval gets a read-only comptime heap (frozen into rodata) for
    reflection data.
  - Runtime reflection (`core/reflect`, `member_dyn`) stays; rewrite std users
    (serialize, fmt, …) to comptime.
  - `comptime if` / `comptime match` are only the statement/expression forms
    above (user, 2026-12-11): **no** declaration-level `comptime if`, no
    `X :: comptime if …` constants, no choosing a namespace by `comptime if`;
    `#when` stays as is. Possible later: build settings as constants and
    declaration-level `comptime if` limited to them, replacing `#when`.
  - Update `editors/tree-sitter-nest`, `editors/vscode` and `editors/zed`
    (grammar, highlighting) in the same step for every new syntax.
- `#when`: placement after `::` like other directives
  (`tests :: #when(test) namespace {...}`); a false condition removes the
  declaration entirely (it does not become null). Document it.
- Step 7 (twig): git deps as a Cargo-style table
  `json = { git = "https://...", tag = "v1.2", path = "packages/json" }`, at
  most one of `tag`/`rev`/`branch` (default: remote's default branch), `path`
  relative to the repo root (one clone per repo+commit shared). Spawns the
  `git` CLI; checkouts cached per project under its build dir; `nest.lock`
  pins exact commits (`twig update` re-resolves). Every package keeps sources
  under `src/`, including `packages/core` and `packages/std` (coordinate with
  step 6). Workspaces: root `nest.toml` with `[workspace] members = [...]`,
  `[workspace.package]` and `[workspace.dependencies]`, members use
  `version.workspace = true` / `json = { workspace = true }` (or inline-table
  form if the TOML reader lacks dotted keys — add them if cheap); one
  `nest.lock` and build dir at the root; `twig build`/`test` at the root acts
  on every member. Dogfood with `packages/*` + `twig`. Then a full `nest.toml`
  reference page.
