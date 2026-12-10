# Handoff

Living state of the multi-step overhaul requested on 2026-12-10. Update this file
after every step (the `handoff` skill describes the format) and commit it
with the step it describes (`docs: update handoff`).

## Workflow (how this work is run)

- An orchestrating session hands each step to **one subagent at a time** (never
  parallel). Use `opus` for hard steps (GC, comptime, runtime), `sonnet` for
  mechanical ones (docs sweeps, renames). Keep each subagent under ~200k tokens of
  context: split a step into sub-steps when it is big, and give the subagent this
  file plus the exact paths it needs instead of having it re-explore everything.
- Commits: a plain conventional-commits title (`feat: ...`, `fix: ...`,
  `docs: ...`), **no body, no co-author trailer**. Commit as you go, small.
- Update the docs (`docs/src/content/docs/**`) and the spec (`spec/*.md`) in the
  same commit as the feature that changes them.
- Ask the user when uncertain; batch questions together.

## Environment (Windows dev machine)

- LLVM 21 (full dev build with `llvm-config` and static libs):
  `C:\Users\olimi\Documents\software\llvm-21`, exported globally as
  `LLVM_SYS_211_PREFIX`. The `C:\Program Files\LLVM` install is clang-only and
  is **not** usable by llvm-sys.
- Rust nightly MSVC toolchain, Visual Studio 18 (2026) Community, `just`, `clang`
  21. There is no `cc` on PATH. Docker is available (useful for checking Linux
  builds); WSL has no Linux distro.

## Plan and status

| # | Step | Status |
|---|------|--------|
| 1 | Replace Boehm with a precise, **moving** GC (in Nest if feasible, else C). Add a `Pin` mechanism for pointers handed to C; warn/error on unpinned managed pointers passed to C. | pending |
| 2 | Move `nestc/runtime/nest_builtins.c` into Nest; C runtime is a bare minimum. | pending |
| 3 | Windows support (build + tests). | pending |
| 4 | Comptime/reflection design (proposal for the user first), make `#when` placement consistent. | pending |
| 5 | Spec ↔ implementation compliance audit. | pending |
| 6 | Review `packages/core` and `packages/std` for reorganization (no new features except `Pin`). | pending |

## Decisions so far

- GC: user wants **moving/copying**. LIR already computes precise live sets per
  safepoint with reloc semantics (`nestc/src/lir/safepoint.rs`,
  `Safepoint` in `nestc/src/lir/mod.rs`); codegen currently emits nothing for
  them (`nestc/src/codegen/llvm/unit.rs` header). The lowering (shadow stack vs
  LLVM statepoints) is the step-1 agent's call; record which and why here.
- `#when`: make placement consistent with the other directives (after `::`, as
  in `tests :: #when(test) namespace {...}`), and document the semantics: a false
  condition removes the declaration entirely (it does not become null).
- Runtime is single-threaded today.

## Suggested skills

- `handoff` — to rewrite this file at the end of a step.
