# Handoff

Living state of the multi-step overhaul requested on 2026-12-10. Update this file
after every step (the `handoff` skill describes the format) and commit it
with the step it describes (`docs: update handoff`).

## Workflow (how this work is run)

- **Always use subagents (user requirement).** The session reading this file is
  the orchestrator: it does not implement steps itself. It spawns a subagent
  for every step / sub-step (implementation, fixes, docs) and only reviews,
  runs final checks, updates this file and merges. A fresh session resuming
  from this file must do the same.
- An orchestrating session hands each step to **one subagent at a time** (never
  parallel). Use `opus` for hard steps (GC, comptime, runtime), `sonnet` for
  mechanical ones (docs sweeps, renames). Keep each subagent under ~200k tokens of
  context: split a step into sub-steps when it is big, and give the subagent this
  file plus the exact paths it needs instead of having it re-explore everything.
  ~150k tokens per subagent is a **soft** target (user): keep context lean
  (excerpts, no re-deriving designs), scope each agent to one sub-step, but let
  it finish its task rather than forcing it to quit at a number.
- Subagents may be blocked from editing/committing HANDOFF.md by the permission
  classifier; the orchestrator then applies the update from the agent's report.
- Commits: a plain conventional-commits title (`feat: ...`, `fix: ...`,
  `docs: ...`), **no body, no co-author trailer**. Commit as you go, small.
- Update the docs (`docs/src/content/docs/**`) and the spec (`spec/*.md`) in the
  same commit as the feature that changes them.
- Ask the user when uncertain; batch questions together.
- **Linux (Docker) runs only for native changes** (user, 2026-12-11): run them
  when a change touches C / the runtime / platform code (e.g. replacing a C
  library, `nest_runtime.c`, page source, linking). Compiler-only or
  language-only changes are tested on Windows only. Docker recipe: image
  `nest-ci`; `git -c core.autocrlf=false archive HEAD` (CRLF breaks the
  justfile); `unset CARGO_TARGET_DIR`, mount a volume at `nestc/target`;
  symlink `clang` → `clang-21` (nestc/.cargo/config.toml wants `clang`).

## Environment (Windows dev machine)

- LLVM 21 (full dev build with `llvm-config` and static libs):
  `C:\Users\olimi\Documents\software\llvm-21`, exported globally as
  `LLVM_SYS_211_PREFIX`. The `C:\Program Files\LLVM` install is clang-only and
  is **not** usable by llvm-sys.
- Rust nightly MSVC toolchain, Visual Studio 18 (2026) Community, `just`, `clang`
  21. There is no `cc` on PATH. Docker is available (useful for checking Linux
  builds); WSL has no Linux distro.

## Windows status (after 4515936)

Build and test (Git Bash), with
`LLVM_SYS_211_PREFIX='C:\Users\olimi\Documents\software\llvm-21'`:
`just build` / `just test` (nestc, nest-lsp, grammar; the twig/core/std recipes
skip themselves on Windows). CI runs the same on `windows-2025` (LLVM 21.1.8
release archive in `C:\llvm`, `CC=clang`). The 4 Win64-ABI/f128 failures below
are `#[cfg_attr(windows, ignore)]`; nest-lsp 41/41 pass.

- nestc links `LLVM-C.dll` on Windows (static LLVM libs use static CRT + rpmalloc
  and crashed against Rust's CRT); `build.rs::link_llvm_dll` copies the DLL next to
  `nestc.exe`. inkwell feature `llvm21-1-no-llvm-linking` on Windows only.
- C compiler: `CC` → `cc` → `clang`; archiver `AR` → `ar` → `llvm-ar`.
- The core collector (1e) runs on Windows too; `NEST_NO_GC` and Boehm are gone
  (branch `gc-1e`).
- `nest_runtime.c` has Windows stand-ins (stack limit, environ, dir listing,
  binary stdio, pipe/setenv/poll via WSAPoll; fork/waitpid → ENOSYS; links ws2_32).
- Program link driver defaults to `clang` + `-rtlib=compiler-rt` on Windows;
  compiler runs on a 64 MiB thread; source paths normalized to `/`.
- Tests: 861 pass / 4 fail / 4 ignored of 869 (`cargo test -p nestc --lib`, after 1d).
  Failing: 3 × `extern("c")` aggregates (Win64 C ABI not implemented), and
  `f128_computes_compares_converts_and_prints` (Win64 fp128/i128 convention into
  `nest_builtins.c`). Ignored on Windows: `many_units_make_one_object` (no `ld -r`),
  `the_std_floor_…` (fork), `memory_nothing_reaches_is_collected` (no GC),
  `recursion_past_the_end_of_the_stack_traps` (ulimit). On `gc-1e`: 862 pass /
  0 fail / 7 ignored (the 4 failures above are now `cfg_attr(windows, ignore)`,
  `memory_nothing_reaches_is_collected` un-ignored).
- Not yet run on Windows: twig, core/std suites (twig needs process spawning).
  Linux (Boehm path) re-checked in Docker on 2026-12-10: `just test` all green.
- Open for step 3: `-o prog` gives no `.exe`; std is POSIX-only (open flags, int
  sockets, no WSAStartup); `--no-std` own-entry link uses GNU flags; re-check
  `nestc --emit ast`.

## Resume here (1e in progress, 2026-12-10)

Work is on branch **`gc-1e`** (not merged into main, not pushed; main is 9 ahead
of origin, unpushed — ask the user before pushing). `wip/1e-collector` and
`git stash@{0}` hold the old WIP and can be dropped once 1e is merged.

1e-i done (commits aca67ce..fc28708): non-moving mark-sweep collector in
`packages/core/gc/` (`collector.nest` is the `#lang("collector")` +
`#lang("gc_barrier")` claim; `heap`, `mark`, `table`, `floor`, `gc`). 16-byte
header (descriptor, count); 32 KiB blocks per size class (31 classes, ≤ 8 KiB)
with object-start + mark bitmaps; large objects block-aligned on their own;
address hash table → owner for interior pointers. Roots: shadow-stack frames,
`_NEroots`, `gc_leak` set; non-object-start references ignored (dead memory
roots OK). Trigger: allocated-since ≥ survived (min 8 MiB) or `gc_collect()`.
`free` is a hint; `NEST_GC_POISON` (0xDB, no reuse), `NEST_GC_VERIFY`,
`NEST_GC_STRESS=<n>`. One dirty flag per block/large object (set on alloc and
by `_NEbarrier`, cleared by sweep; unread until 1f). Functions in the collector
directory get no frames/barriers (`FunctionAttrs::collector`). `.nlib` of a
`gc=none` library claiming `#lang("collector")` carries `collector=true` and may
link into precise programs (untested: core's collector does not need it).
**Floor design (orchestrator-accepted):** the C page source is a
`core.gc.Floor` struct of `*extern("c")` fn pointers installed at run time by
`core.gc.gc_install(...)`; std's start calls `std/rt/alloc.nest::install_collector()`
after `nest_init()`. Keeps core free of C declarations; `--no-std` programs
install their own floor. Boehm removed everywhere (build.rs, link.rs,
install.rs, nest_runtime.c, justfile, CI, release, README, docs).

1e-ii **stopped mid-way** (session out of budget). Committed on `gc-1e`
(601bf24..b21e98e): 1 MiB mmap/VirtualAlloc page chunks; allocation rejected in
the collector directory; test for the `collector=true` exemption; a test hook
running nestc's tests under `NEST_GC_STRESS`/`NEST_GC_VERIFY`, and the bugs it
found (C strings / argv kept reachable across C calls, `parse_f64`, C string
address without heap move). An uncommitted edit to `internals/gc.md` was left in
the tree — review it. The agent was about to run Linux (Docker, full + stress)
and Windows `just test` on HEAD: **neither has been run on b21e98e.**

Still to do for 1e (sub-step 1e-ii), re-check each against the commits above:
1. Linux (and the POSIX page path) in Docker: `just build` + `just test` incl.
   core/std/twig suites and examples. macOS unchecked (CI will cover it).
2. Run the whole codegen suite under `NEST_GC_STRESS` and `NEST_GC_VERIFY=1`
   (e.g. a test hook that sets them for every program run).
3. Pages from 1 MiB `mmap`/`VirtualAlloc` chunks instead of aligned malloc.
4. Sema check: no `new`/`make`/capturing closures in the collector directory.
5. Tests for the `collector=true` exemption and frame/barrier elision.
6. Update gc.md / this file; merge `gc-1e` into main when green.

Then 1f (moving nursery), 1g (`Pin` + FFI lint), 1h (performance). **Then step
3 (Windows) in full before anything else** (user, 2026-12-10): the whole
language — nestc, std, twig, the core/std/twig suites, examples — must work on
Windows before steps 2, 4–7. The user wants the GC fully implemented (1e–1h)
before anything else.

## Plan and status

| # | Step | Status |
|---|------|--------|
| 1 | Replace Boehm with a precise, **moving** GC (in Nest if feasible, else C). Add a `Pin` mechanism for pointers handed to C; warn/error on unpinned managed pointers passed to C. | 1a–1d done. 1e-i done on branch `gc-1e`; 1e-ii next — see "Resume here". Then 1f–1h per gc.md. |
| 2 | Move `nestc/runtime/nest_builtins.c` into Nest; C runtime is a bare minimum. | pending |
| 3 | Windows support (build + tests). **Next after step 1; blocks steps 2, 4–7** (user): the whole language works on Windows, std and twig included. | partial: nestc builds, its tests run (see Windows status) |
| 4 | Comptime/reflection + `#when` placement. | designed with the user (see Decisions); implement after 1–3 |
| 5 | Spec ↔ implementation compliance audit. | pending |
| 6 | Review `packages/core` and `packages/std` for reorganization (no new features except `Pin`). | pending |
| 7 | twig: git dependencies + `nest.lock`, package sources under `src/`, document `nest.toml` fully in the docs. Needs process spawning on Windows (step 3). | pending — design decided (see Decisions) |

## Step 1b notes (for 1c and later)

- `nestc/src/lir/gc_desc.rs`: a pass after lowering (before safepoints, in
  `lir::lower`) prepends `Operand::Const(Global(desc))` to every `New` (args
  `[desc]`) and `Make` (args `[desc, n]`). Descriptors are `[N]u32` internal
  globals `desc.<T>` / `desc.[]<T>` (symbol `_ND<n>`), one per type and form;
  the format is in the module header and in gc.md. `describe(words)` renders
  one for tests. `encode` is public; 1c's frame maps / static root tables
  should reuse `Cx::layout` (make it public) for their per-slot layouts.
- `_NEalloc(desc, size, align)` → `Allocator.alloc(self, desc: *Desc, size,
  align)`. `Desc { size, flags, n }` lives in `core/mem/alloc.nest` (gc.md said
  `gc.Desc`; the collector package can re-export it). Boehm / NO_GC ignore it.
- Only *allocated* types get descriptors; rooted (stack/static) types are 1c.
- core/std test suites still not run on Windows (`nestc --test --no-std` on
  `packages/core` fails on an unrelated `os.nest` import without twig).

## Step 1c notes (for 1d and later)

- `-C gc=precise|none` (`GcMode` in `common/options.rs`, default `precise`),
  rendered into `.nlib` settings; `library::read::load` refuses a library
  built with the other mode. 1e: the collector package must be built with
  `gc=none` yet linked into precise programs, so that check needs an exemption
  (e.g. for a package claiming `#lang("collector")`).
- LIR: `FunctionAttrs.frame: Option<GcFrame { roots, memory }>`, set by
  `safepoint::annotate(unit, frames)`. Memory roots = root locals with an
  `Rvalue::Ref` of a place with no `Deref`. Back edges are ignored (no polls).
- Codegen `codegen/llvm/roots.rs` (child module of `unit.rs`): frame alloca
  `{prev, map, slots}` zeroed on entry, push/pop on `nest_gc_top`; register
  roots copied to the frame before each call safepoint and back by `settle`
  *before* the result is stored (`take`, `New`/`Make` re-take the dest place
  after the alloc; `sret` goes via scratch when roots are pending). Frame map =
  descriptor of the slot area (`gc_desc::frame_map`, `size 0 Layout`, offsets
  relative to `slots`), deduped per module as `gc.map.N`.
- Static roots: each build emits `_NEroots.<package>` (`""` for a program's own
  files) = `(addr, desc)` pairs + null pair (`gc_desc::static_roots`); a program
  (`!library && (precise || std_runtime)`) defines `nest_gc_top` and
  `_NEroots` (null-terminated list of tables) in `entry::define_gc`. The
  runtime reads both by name — no `nest_gc_init` call (deviation from gc.md).
- Runtime: `NEST_GC_VERIFY=1` walks frames + tables at every `nest_alloc` /
  `nest_gc_collect` (not literally every safepoint), aborts on a malformed
  chain/map/descriptor or implausible reference (Boehm: heap pointer to no
  object), prints `nest: gc verify: N checks, F frames, R roots, S statics` at
  exit. `nest_guard_run` saves/restores `nest_gc_top`.
- Tests: `the_shadow_stack_verifies_at_every_allocation` (runs
  `testdata/gc/roots.nest`, `escapes`, `promotes` under verify),
  `gc_none_emits_no_shadow_stack`, `a_root_live_across_a_call_gets_a_frame_slot`,
  `statics_holding_references_are_in_the_root_table`. LIR snapshot helpers set
  `gc=none` so dumps don't carry the root-table globals.
- For 1d: write barriers go on heap stores of references; stores into a frame
  slot or a memory root (frame storage) need none. Known gap: memory roots are
  listed at every safepoint even after they are dead, so one may hold a
  pointer escape analysis already freed — harmless for Boehm, but the 1e/1f
  collector must tolerate it (or liveness must cover memory roots).
- Not checked on Linux (Boehm path) — run the suite in Docker before 1e.

## Step 1d notes (for 1e and later)

- `lir/barrier.rs` (after `safepoint::annotate`, only under `gc=precise`) sets
  `Stmt::barrier` on: Assign / Call-dest whose place has a `Deref` and whose
  type `Roots::is_root`; `Memcpy` whose dest is `*T` with `T` a root type.
  Not on frame/static places (no `Deref`) nor `Memset`. Pretty dump: `@barrier`.
- Elision: store through a local holding an object `New`/`Make` made in the
  same block with no safepoint since (fresh-ness follows bare local copies;
  address-taken locals never fresh; exactly one `Deref`, only `Field`s before
  it). **1e/1f must allocate non-nursery objects (LOS, or mature in 1e) with
  dirty cards / remembered**, since their first stores are unbarriered.
- Codegen (`unit.rs::barrier`): after the store (and `settle`), calls
  `_NEbarrier(slot: *u8, bytes: usize)` — Assign slot computed before the
  store, Call dest re-taken after the call, Memcpy uses its dest/len operands.
  Out-of-line call; 1f may inline the card mark.
- `_NEbarrier` is defined by `entry::forward_allocator` (beside `_NEalloc`…)
  as an empty function when the program is `precise` or links a precise
  library. 1e: make it mark cards (e.g. forward to the collector).
- `--no-std` **programs** default to `gc=none` (driver, before `-C` settings);
  `--no-std` **libraries** stay `precise` (core is built `--no-std` and std
  programs link it). Library check is now one-way: precise build refuses a
  `none` library; a `none` build may load a precise one
  (`Session::precise_libraries` → `RootTables::precise_libraries`), and then
  still defines `nest_gc_top`/`_NEroots`/`_NEbarrier`. The 1e collector
  exemption (`none` library in a precise program) is still to do.
- Spec: §2 statics are roots; §3.3 empty slices have no pointer identity;
  §6.4.1 precise/moving collector, roots, invisible write barrier. Docs:
  `language/memory.md` (“What the collector sees”), toolchain table + `-C`
  help, `no-std/allocator.md`, `no-std/index.md`, gc.md (1d as implemented).
- Tests: `heap_stores_of_references_get_a_write_barrier`,
  `a_no_std_program_defaults_to_gc_none`, `a_gc_none_build_reads_a_precise_library`.

## Decisions so far

- GC design: `docs/src/content/docs/internals/gc.md` (sub-steps 1b–1h with the
  files per step; 1g needs only 1b, the rest is a chain). In brief: precise
  **shadow stack** lowered from the LIR live sets (not LLVM statepoints: no stack
  walker / stackmap parsing, works on wasm32); statics as roots via per-package
  tables; evacuating nursery of 32 KiB blocks + non-moving mark-sweep mature space
  + large-object space; one-word header → type descriptor; card-marking barrier;
  `-C gc=precise|none`; `Pin.<T>` in `core/mem`; collector written in Nest
  (`packages/core/gc/`, compiled with `gc=none`) plus a tiny C page source.
  **Boehm support is dropped entirely in 1e** (user, explicit): no Boehm
  fallback, no `BDW_GC_PREFIX`, remove it from build.rs, link.rs, justfile,
  nest_runtime.c, README, CI (`.github/`) and docs. The only collectors left
  are the custom one and `-C gc=none`. Any Boehm comparison in 1h uses an old
  commit, not a build option.
  Orchestrator decisions after 1c: (a) the package claiming
  `#lang("collector")` is exempt from the `gc` mode library check (it is built
  with `gc=none` and links into precise programs); (b) `--no-std` builds default
  to `gc=none` (no collector exists there unless the program brings one),
  `-C gc=precise` opts in; (c) 1e ends by running the suite on Linux in Docker.
  User confirmed (gc.md open questions): `Pin` in `core/mem` re-exported by std;
  warning for unpinned `c.from_ptr` (silenced by `c.from_ptr_unpinned`), error
  for managed refs in `extern("c")` signatures; v1 moves only the nursery
  (mature-space compaction later); empty slices may lose pointer identity.
- Step 4 (comptime), decided with the user — between C++26 reflection and Zig
  comptime, **no quoting/codegen** (future):
  - `comptime` keyword: `comptime for`, `comptime if`, `comptime match`,
    replacing the parser-level `#comptime for` (`parse_comptime_for` in
    `nestc/src/parser/expr.rs`, literal ranges only). Expanded/pruned per
    instantiation during monomorphization; comptime bodies type-checked per copy,
    dead branches never checked.
  - Typed member access in an unrolled loop: `v.[m]` (`m` a comptime `Member`).
  - `comptime for` iterates: const ranges with any const bounds, const
    arrays/slices, `type_info.<T>().members` / `.variants`; tuples of types later.
  - Const generics extended to structs and enums (structural equality: ints,
    bool, char, enums, structs/tuples/arrays of those, `str` by content, floats by
    bit pattern); any compile-time-known constant may be passed as a generic
    argument. Rewrite spec §5 (currently forbids aggregate const params). If this
    proves hard, stop and propose alternatives to the user.
  - const_eval gets a read-only comptime heap (frozen into rodata) for reflection
    data (`Member`/`TypeInfo` hold slices and strings).
  - Runtime reflection (`core/reflect`, `member_dyn`) stays; rewrite std users of
    it (serialize encode/decode, fmt, …) to the comptime system.
- Step 7 (twig), decided with the user: twig supports only path dependencies
  today (`twig/src/manifest.nest`). Git deps are a Cargo-style table,
  `json = { git = "https://...", tag = "v1.2" }`, with at most one of
  `tag`/`rev`/`branch` (default: the remote's default branch). A repo holding
  several packages is addressed with `path` relative to the repo root:
  `json = { git = "https://...", tag = "v1.2", path = "packages/json" }`
  (default: the repo root; one clone per repo+commit is shared by every package
  taken from it). Twig spawns the
  `git` CLI; checkouts are cached **per project** (under the project's build
  dir); a `nest.lock` pins every git dep to an exact commit (`twig update`
  re-resolves). Every package keeps its sources under `src/` (like Rust) —
  this includes moving `packages/core` and `packages/std` sources (coordinate
  with step 6). Then write a full `nest.toml` reference page in the docs.
- Step 7 also adds **workspaces**, Cargo-like and simple: a root `nest.toml`
  with `[workspace] members = ["packages/*", ...]`; shared values in
  `[workspace.package]` (version, authors, … — whatever package fields exist) and
  `[workspace.dependencies]`; a member references them with
  `version.workspace = true` / `json = { workspace = true }` (or the inline-table
  equivalent if twig's TOML reader lacks dotted keys — add them if cheap). One
  `nest.lock` and one build dir at the workspace root; `twig build`/`test` at the
  root acts on every member, inside a member on that member. Candidate to dogfood:
  the repo's own `packages/*` + `twig`.
- `#when`: make placement consistent with the other directives (after `::`, as
  in `tests :: #when(test) namespace {...}`), and document the semantics: a false
  condition removes the declaration entirely (it does not become null).
- Runtime is single-threaded today.

## Suggested skills

- `handoff` — to rewrite this file at the end of a step.
