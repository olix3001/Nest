//! What the LLVM backend has to get right, checked against real modules.
//!
//! Each test compiles source the whole way — parse, infer, monomorphize, lay
//! out, lower, split, emit — and then reads the LLVM IR that came out. Reading
//! the text rather than the object is deliberate: a `.o` is only inspectable
//! with more tools, and every property below is one the IR states outright.
//!
//! **`module.verify()` runs on every emission** (see the parent module), so each
//! of these is also an assertion that LLVM accepts what was built. That is the
//! part that catches the mistakes worth catching — a type that disagrees with a
//! signature, a block with two terminators — and it is how the `*dyn Trait`
//! receiver bug was found.

use std::path::{Path, PathBuf};

use super::*;
use crate::codegen::Codegen;
use crate::sema::analyze;
use crate::sema::session::{MemLoader, Session};

/// Compile `src` and hand back the LLVM IR of its one unit, as lowered: no
/// optimization pipeline has run over it.
fn ir(src: &str) -> String {
    ir_at(src, OptLevel::O0)
}

/// [`ir`], with LLVM's standard pipeline for `level` run over the module first.
/// What a test wants this for is the *optimizer's* answer to something the
/// lowering deliberately leaves to it (§11).
fn ir_at(src: &str, level: OptLevel) -> String {
    ir_with(src, level, false)
}

/// [`ir`], for a compilation that is producing a **library** rather than a whole
/// program. The one thing it changes is linkage (`Options::library`).
fn library_ir(src: &str) -> String {
    ir_with(src, OptLevel::O0, true)
}

/// [`ir`], for a target other than the host. What it is for is a convention
/// this machine cannot *run* — reading the IR is a weaker test than linking
/// against a C shim, but for the other architecture it is the only one
/// available, so the expectations are written as the exact signatures a C
/// compiler emits for the same declarations.
fn ir_for(triple: &str, src: &str) -> String {
    ir_in(src, OptLevel::O0, false, Some(triple))
}

fn ir_with(src: &str, level: OptLevel, library: bool) -> String {
    ir_in(src, level, library, None)
}

fn ir_in(src: &str, level: OptLevel, library: bool, triple: Option<&str>) -> String {
    ir_gc(src, level, library, triple, Default::default())
}

fn ir_gc(
    src: &str,
    level: OptLevel,
    library: bool,
    triple: Option<&str>,
    gc: crate::common::options::GcMode,
) -> String {
    let mut session = Session::with_loader(Box::new(MemLoader::new().with("main", src)));
    session.options.library = library;
    session.options.gc = gc;
    let file = session.load_entry("main").expect("entry loads");
    analyze(&mut session, file);
    assert!(!session.has_errors(), "{:#?}", session.diagnostics);
    let layouts = crate::ir::layout::Layouts::new(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        session.options.target,
    );
    let program = crate::lir::lower(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        &layouts,
        &session.options,
        &session.lang_items,
        &session.sources,
    );

    let mut backend = LlvmBackend::default();
    backend.target_info(triple).expect("the target resolves");
    let mut options = session.options.clone();
    options.opt_level = level;
    backend.configure(&options);
    let dir = std::env::temp_dir().join("nestc-llvm-tests");
    std::fs::create_dir_all(&dir).unwrap();
    let out: PathBuf = dir.join(format!("{:x}.{}.ll", hash(src), unique()));
    backend
        .emit_unit(program.unit(), OutputKind::Ir, &out)
        .unwrap_or_else(|e| panic!("emitting:\n{e}"));
    std::fs::read_to_string(&out).unwrap()
}

/// A name for a temporary file that two tests running at once cannot share.
///
/// The hash alone is not enough: two tests may compile the *same* source to
/// check two different things about it, and the test harness runs them on
/// different threads — so they would write and read one file and one of them
/// would see the other's truncation. The counter is what keeps them apart.
fn hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn unique() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// **A function comes out, with its mangled symbol and its signature.**
///
/// The floor: if this fails nothing else here means anything.
#[test]
fn a_function_is_emitted_under_its_symbol() {
    let text = ir("@public add :: func (a: i32, b: i32) -> i32 { return a + b }\n");
    assert!(
        text.contains("define internal i32 @_NC3add(i32 %0, i32 %1)"),
        "{text}"
    );
}

/// **A `-C overflow=trap` build really does check.**
///
/// The checked opcode is not a flag on an add (§7d) — it is LLVM's
/// `with.overflow` intrinsic, the pair it returns, and a branch on the second
/// member. Seeing the intrinsic is what says the trap survived to the machine.
#[test]
fn a_checked_add_is_llvms_overflow_intrinsic() {
    let text = ir("@public add :: func (a: i32, b: i32) -> i32 { return a + b }\n");
    assert!(
        text.contains("@llvm.sadd.with.overflow.i32"),
        "a trapping build emitted no overflow check:\n{text}"
    );
}

/// **A wrapping build emits the plain instruction, with no `nsw`.**
///
/// `add` is *defined* to wrap (§10), so the flag that would let LLVM assume the
/// overflow did not happen must not be set — that flag is exactly how a
/// wrapping program becomes undefined behaviour.
#[test]
fn a_wrapping_add_is_a_plain_add_with_no_overflow_flag() {
    let mut session = Session::with_loader(Box::new(MemLoader::new().with(
        "main",
        "@public add :: func (a: i32, b: i32) -> i32 { return a + b }\n",
    )));
    session.options.overflow = crate::common::options::OverflowMode::Wrap;
    let file = session.load_entry("main").expect("entry loads");
    analyze(&mut session, file);
    assert!(!session.has_errors(), "{:#?}", session.diagnostics);
    let layouts = crate::ir::layout::Layouts::new(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        session.options.target,
    );
    let program = crate::lir::lower(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        &layouts,
        &session.options,
        &session.lang_items,
        &session.sources,
    );
    let mut backend = LlvmBackend::default();
    backend.target_info(None).unwrap();
    let dir = std::env::temp_dir().join("nestc-llvm-tests");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("wrapping.ll");
    backend
        .emit_unit(program.unit(), OutputKind::Ir, &out)
        .unwrap();
    let text = std::fs::read_to_string(&out).unwrap();

    assert!(
        !text.contains("with.overflow"),
        "a wrapping build checked:\n{text}"
    );
    assert!(text.contains("add i32"), "{text}");
    assert!(
        !text.contains("add nsw") && !text.contains("add nuw"),
        "a wrapping add carries an overflow flag, which makes it undefined:\n{text}"
    );
}

/// **An aggregate's padding is written out, and it is packed only when it has
/// to be.**
///
/// LIR decided the layout; the type here has to *be* that layout rather than one
/// LLVM derived, and explicit padding is what makes those the same thing. An
/// ordinary struct then lays out the way LLVM would have laid it out anyway, so
/// it is declared **unpacked** and keeps the alignment its ABI gives it — which
/// is what a C caller passing one by value depends on. A `#packed` or
/// `#align(N)` struct is the case LLVM's own rules would move, and only that one
/// is packed; `<{` in the text is how the IR says so.
#[test]
fn an_aggregate_is_packed_only_when_its_layout_needs_it() {
    let text = ir("\
P :: struct { a: u8, b: i32 }
@public get :: func (p: P) -> i32 { return p.b }
");
    // `a` at +0, three bytes of padding, `b` at +4 — the layout engine's answer,
    // reproduced exactly.
    assert!(
        text.contains("i8, [3 x i8], i32"),
        "the padding does not match the layout:\n{text}"
    );
    assert!(
        !text.contains("<{ i8, [3 x i8], i32 }>"),
        "an ordinary aggregate is packed, which loses its ABI alignment:\n{text}"
    );

    // The same members, laid out with no padding at all: LLVM would put `b` at
    // +4, so this one is packed.
    let text = ir("\
P :: #packed struct { a: u8, b: i32 }
@public get :: func (p: P) -> i32 { return p.b }
");
    assert!(
        text.contains("<{ i8, i32 }>"),
        "a `#packed` aggregate is not packed:\n{text}"
    );

    // And an over-aligned one, where LLVM's alignment for the fields is 4 and
    // the layout says 16: packed, so that nothing moves.
    let text = ir("\
P :: #align(16) struct { a: u8, b: i32 }
@public get :: func (p: P) -> i32 { return p.b }
");
    assert!(
        text.contains("<{ i8, [3 x i8], i32, [8 x i8] }>"),
        "an `#align` aggregate is not packed:\n{text}"
    );
}

/// **A member read is a byte offset, not a struct index.**
///
/// The `getelementptr i8` is the whole of the second design note in `unit.rs`:
/// one layout engine, and it already ran.
#[test]
fn a_member_read_is_a_byte_offset() {
    let text = ir("\
P :: struct { a: u8, b: i32 }
@public get :: func (p: P) -> i32 { return p.b }
");
    assert!(
        text.contains("getelementptr i8"),
        "a member read went through a typed index:\n{text}"
    );
}

/// **A `bool` is a byte in every slot.**
///
/// An `i1` in memory is the mistake this is about: it makes a struct member
/// sometimes one bit and sometimes one byte, and the wrong answer is an offset
/// rather than an error. The `i1` a comparison produces is widened at once.
#[test]
fn a_bool_is_a_byte_and_a_comparison_is_widened_into_one() {
    let text = ir("@public less :: func (a: i32, b: i32) -> bool { return a < b }\n");
    assert!(
        text.contains("define internal i8 @_NC4less"),
        "a bool is not a byte:\n{text}"
    );
    assert!(
        text.contains("zext i1"),
        "the comparison was not widened:\n{text}"
    );
    // The comma matters: `alloca i1` is a prefix of `alloca i128`, and `core`
    // has a 128-bit local in it (`reflect.TypeId`).
    assert!(
        !text.contains("alloca i1,"),
        "an i1 reached a slot:\n{text}"
    );
}

/// **A `-> void` function returns nothing**, rather than an `undef` of a type no
/// machine has. §9 erases `void` from every slot, parameter and argument, and
/// the terminator is part of "every".
#[test]
fn a_void_function_returns_void() {
    let text = ir("@public nothing :: func (a: i32) -> void { let b := a + 1 }\n");
    assert!(text.contains("define internal void @_NC7nothing"), "{text}");
    assert!(text.contains("ret void"), "{text}");
}

/// **A dynamic dispatch passes the receiver's data pointer**, not the fat
/// pointer.
///
/// A `*dyn Trait` is `{ data, vtable }` and the slot's type is `func(*void, …)`.
/// Passing the pair would be a two-word argument against a one-word parameter —
/// which reads fine in a LIR dump and is the reason this test exists at the
/// level that can see it. LLVM's verifier is what caught it.
#[test]
fn a_dynamic_call_passes_the_data_pointer() {
    let text = ir("\
Describe :: trait { weight :: func (self: *Self) -> i32 }
Rock :: struct { kg: i32 }
impl Describe for Rock { weight :: func (self: *Rock) -> i32 { return self.kg } }
@public heft :: func (d: *dyn Describe) -> i32 { return d.weight() }
");
    // One `ptr` argument, from the vtable slot's own signature.
    assert!(
        text.contains("call i32 %") || text.contains("call i32 ("),
        "no indirect call:\n{text}"
    );
    assert!(
        !text.contains("call i32 %4(%\"*dyn Describe\""),
        "the fat pointer was passed whole:\n{text}"
    );
}

/// **A vtable is an immutable global of function pointers** (§7b), reached by an
/// ordinary member read — not a construct the backend has a case for.
#[test]
fn a_vtable_is_a_constant_global() {
    // The **coercion** is what builds one: a unit that only ever receives a
    // `*dyn Describe` names no concrete type and needs no table.
    let text = ir("\
Describe :: trait { weight :: func (self: *Self) -> i32 }
Rock :: struct { kg: i32 }
impl Describe for Rock { weight :: func (self: *Rock) -> i32 { return self.kg } }
@public heft :: func (r: *Rock) -> i32 {
  let d: *dyn Describe := cast.<*dyn Describe>(r)
  return d.weight()
}
");
    assert!(text.contains("vtable"), "no vtable at all:\n{text}");
    assert!(
        text.lines()
            .any(|l| l.contains("vtable") && l.contains("constant")),
        "the vtable is not an immutable global:\n{text}"
    );
}

/// **Every branch is a `switch`** — one form for all of them, so there is no
/// `br`/`switch` pair to keep in step (§10).
///
/// Including the two-way ones: a match on integer literals is a *comparison
/// chain* (§4), so what comes out is `eq.i32` and then a switch on the `bool`
/// that produced — an `i8` here, since a `bool` is a byte. A one-bit switch is
/// fine on every target, and having no second form is the point.
#[test]
fn every_branch_is_a_switch() {
    let text = ir("\
@public pick :: func (a: i32) -> i32 {
  match a { 1 => { return 10 }, 2 => { return 20 }, _ => { return 0 } }
}
");
    assert!(text.contains("switch i8"), "{text}");
    assert!(
        text.contains("icmp eq i32"),
        "the arms were not compared:\n{text}"
    );
    // No conditional branch anywhere: the switch is the only branching form.
    assert!(
        !text.contains("br i1"),
        "a second branching form appeared:\n{text}"
    );
}

/// **A string's bytes are a private constant**, and a `str` is the header over
/// them (§9). Private because nothing can name it, so each unit gets its own
/// copy and the linker never sees it (§11).
#[test]
fn a_string_is_private_bytes_and_a_header() {
    let text = ir("@public greet :: func () -> str { return \"hi\" }\n");
    assert!(
        text.contains("private constant") && text.contains("c\"hi\""),
        "{text}"
    );
}

/// **The host resolves, and `--target` is honored.**
///
/// The second half is the one that matters: a backend that parsed the triple and
/// then emitted for the host would pass every other test in this file.
#[test]
fn a_target_triple_decides_the_module() {
    let mut backend = LlvmBackend::default();
    let host = backend.target_info(None).expect("the host resolves");
    assert!(matches!(host.pointer_bits, 32 | 64));
    assert!(!host.triple.is_empty());

    let mut backend = LlvmBackend::default();
    let wasm = backend
        .target_info(Some("wasm32-unknown-unknown"))
        .expect("wasm32 resolves");
    assert_eq!(wasm.pointer_bits, 32);
    assert_eq!(wasm.arch, "wasm32");
    assert_eq!(wasm.os, "none");
}

/// **A triple this compiler has no *name* for is refused**, even when LLVM knows
/// it perfectly well.
///
/// The names reach source: `core`'s generated `target.nest` declares
/// `ARCH: Arch :: .x86_64` and a program branches on it. Guessing one produces a
/// `core` that does not compile, which is a confusing way to find out that a
/// target is unsupported.
#[test]
fn a_triple_with_no_name_here_is_refused() {
    let mut backend = LlvmBackend::default();
    let err = backend
        .target_info(Some("powerpc64-unknown-linux-gnu"))
        .expect_err("this compiler has no `powerpc64`");
    assert!(matches!(err, CodegenError::Unsupported(_)), "{err:?}");
}

/// **Every corpus program emits an object file** (`src/testdata/programs`).
///
/// The failures worth catching are the ones a hand-written test does not
/// contain — a type only `core`'s `Result` reaches, an intrinsic one program
/// uses, a `void` member of a `ControlFlow.<void, T>`. Every one of the four
/// bugs this backend has found so far came from here rather than from the tests
/// above it.
#[test]
fn every_corpus_program_emits_an_object() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/src/testdata/programs");
    let out_dir = std::env::temp_dir().join("nestc-llvm-corpus");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut emitted = 0;
    let mut pending: Vec<String> = Vec::new();

    for entry in std::fs::read_dir(dir).expect("the test corpus") {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("nest") {
            continue;
        }
        let src = std::fs::read_to_string(&path).unwrap();
        let mut session = Session::new();
        let file = session
            .sources
            .add(path.to_string_lossy().into_owned(), src.clone());
        let (ast, errs) = crate::parser::parse::Parser::parse_file(&src, file);
        assert!(errs.is_empty(), "parse errors in {path:?}");
        session.asts.insert(file, ast);
        analyze(&mut session, file);
        assert!(
            !session.has_errors(),
            "{path:?}: {:#?}",
            session.diagnostics
        );
        let layouts = crate::ir::layout::Layouts::new(
            &session.defs,
            &session.ir_meta,
            &session.linked,
            session.options.target,
        );
        let program = crate::lir::lower(
            &session.defs,
            &session.ir_meta,
            &session.linked,
            &layouts,
            &session.options,
            &session.lang_items,
            &session.sources,
        );

        let mut backend = LlvmBackend::default();
        backend.target_info(None).unwrap();
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let out = out_dir.join(format!("{name}.o"));
        match backend.emit_unit(program.unit(), OutputKind::Object, &out) {
            Ok(()) => {
                assert!(out.exists(), "{name}: emitted nothing");
                emitted += 1;
            }
            // An intrinsic with no lowering yet. Named, not swallowed.
            Err(CodegenError::Unsupported(why)) => pending.push(format!("{name}: {why}")),
            Err(e) => panic!("{name}: {e}"),
        }
    }

    assert!(emitted > 0, "no program emitted an object");
    // **Empty.** Every program compiles, and an intrinsic that grows a hole
    // again is a test failure rather than a quiet entry on a list.
    assert!(
        pending.is_empty(),
        "some programs no longer emit:\n{}",
        pending.join("\n")
    );
}

/// **A program compiles, links and runs.**
///
/// Everything above this reads what the compiler produced; this runs it. The
/// whole path is here — the synthesized entry point (`lir::entry`) calling
/// `nest_init` and then the program's `main`, an object from this backend, the
/// C runtime, and the platform's linker — and the only thing asserted is what a
/// person at a shell would see: the process's exit status.
///
/// It is **skipped** when no runtime was built beside the compiler, which is the
/// one thing here that needs a C toolchain at build time.
#[test]
fn a_program_links_and_runs() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // A status `main`, so the answer travels out through the process's exit
    // code; and a `void` one, which is a program that exits successfully.
    for (src, status) in [
        (
            "add :: func (a: i32, b: i32) -> i32 { return a + b }\nmain :: func () -> i32 { return add(2, 3) }\n",
            5,
        ),
        (
            "main :: func () { let mut n := 0\n  while n < 3 { n = n + 1 } }\n",
            0,
        ),
        // `value ; count` in both shapes: an aggregate over an array whose
        // length is in its type, and a `make` plus a loop over a slice whose
        // count is a run-time value. 7 + 5 + 3.
        (
            "main :: func () -> i32 {\n\
            \x20 let a: [4]i32 := .{ 7; 4 }\n\
            \x20 let n: usize := 3\n\
            \x20 let s: []i32 := .{ 5; n }\n\
            \x20 return a[2] + s[1] + cast.<i32>(s.len())\n\
             }\n",
            15,
        ),
        // An interpolated string, end to end: the lexer splitting it, the
        // parser keeping the pieces in order, desugaring turning each into a
        // `Display.display` call, and `core/fmt` writing the bytes.
        (
            "main :: func () -> i32 {\n\
            \x20 let w: i32 := 3\n\
            \x20 let h: i32 := 40\n\
            \x20 let s: str := f\"dim: {w}x{h + 2} {{ok}}\"\n\
            \x20 if s == \"dim: 3x42 {ok}\" { return 9 }\n\
            \x20 return 0\n\
             }\n",
            9,
        ),
        // Every `Display` impl `core` ships, including the two values that are
        // their own edge case: the signed minimum, whose magnitude the type
        // cannot hold, and zero.
        (
            "{ Display, start, end } :: import <core/fmt>\n\
             show :: func <T: Display> (v: T) -> str {\n\
            \x20 let mut b := start()\n\
            \x20 v.display(&mut b)\n\
            \x20 return end(&mut b)\n\
             }\n\
             main :: func () -> i32 {\n\
            \x20 let a: i32 := -2147483648\n\
            \x20 let b: u8 := 255\n\
            \x20 let c: usize := 0\n\
            \x20 let d: bool := false\n\
            \x20 let e: char := 'Z'\n\
            \x20 let mut ok: i32 := 0\n\
            \x20 if show(a) == \"-2147483648\" { ok = ok + 1 }\n\
            \x20 if show(b) == \"255\" { ok = ok + 2 }\n\
            \x20 if show(c) == \"0\" { ok = ok + 4 }\n\
            \x20 if show(d) == \"false\" { ok = ok + 8 }\n\
            \x20 if show(e) == \"Z\" { ok = ok + 16 }\n\
            \x20 return ok\n\
             }\n",
            31,
        ),
        // A method call on a literal receiver, through the three impl shapes:
        // concrete, family and blanket. The literal settles on its default
        // before the lookup runs, so each finds the impl a `let x: isize`
        // would. 7 + 11 + 23.
        (
            "A :: trait { a :: func (self: Self) -> i32 }\n\
             B :: trait { b :: func (self: Self) -> i32 }\n\
             C :: trait { c :: func (self: Self) -> i32 }\n\
             impl A for isize { a :: func (self: Self) -> i32 { return 7 } }\n\
             impl <const N: u16> B for int.<N> { b :: func (self: Self) -> i32 { return 11 } }\n\
             impl <T> C for T { c :: func (self: Self) -> i32 { return 23 } }\n\
             main :: func () -> i32 { return (5).a() + (5).b() + (5).c() }\n",
            41,
        ),
        // The C boundary: a libc call declared with `core/c`'s types, a
        // `c.ptr` built from a traced one, and a `c"..."` literal whose
        // trailing NUL is what `strlen` finds. 19 bytes written, and the
        // literal's 12 back through `from_cstr`.
        (
            "c :: import <core/c>\n\
             extern(\"c\") {\n\
            \x20 write :: func (fd: c.int, buf: c.ptr.<c.uchar>, n: c.size_t) -> c.ssize_t\n\
            \x20 strlen :: func (s: c.ptr.<c.char>) -> c.size_t\n\
             }\n\
             main :: func () -> i32 {\n\
            \x20 let s: str := \"write through libc\\n\"\n\
            \x20 let b: []u8 := s.as_bytes()\n\
            \x20 let n: c.ssize_t := write(1, c.from_ptr_unpinned.<u8>(&b[0]), b.len())\n\
            \x20 let lit: c.cstr := c\"hello from C\"\n\
            \x20 if c.null.<u8>().is_null() == false { return 1 }\n\
            \x20 if c.from_cstr(lit) != \"hello from C\" { return 2 }\n\
            \x20 if strlen(lit) != 12 { return 3 }\n\
            \x20 return cast.<i32>(n)\n\
             }\n",
            19,
        ),
        // Reflection, at run time: a walk over a struct's members, each read
        // back through the checked read, and a `TypeId` that tells `usize`
        // from `u64` because the key it hashes keeps `distinct` where LIR
        // erases it. 7 + 11 + 100.
        (
            "r :: import <core/reflect>\n\
             P :: struct { x: i32, y: i64, tag: bool }\n\
             main :: func () -> i32 {\n\
            \x20 let p: P := P { x: 7, y: 11, tag: true }\n\
            \x20 let info: r.TypeInfo := r.type_info.<P>()\n\
            \x20 if info.members.len() != 3 { return 1 }\n\
            \x20 if info.size != 24 { return 2 }\n\
            \x20 if r.type_id.<usize>() == r.type_id.<u64>() { return 3 }\n\
            \x20 if r.type_id.<i32>() != r.type_id.<i32>() { return 4 }\n\
            \x20 let mut total: i32 := 0\n\
            \x20 let mut i: usize := 0\n\
            \x20 while i < info.members.len() {\n\
            \x20   let m: r.Member := info.members[i]\n\
            \x20   if m.name == \"x\" { total = total + r.member_read.<P, i32>(&p, m) }\n\
            \x20   if m.name == \"y\" { total = total + cast.<i32>(r.member_read.<P, i64>(&p, m)) }\n\
            \x20   if m.name == \"tag\" {\n\
            \x20     if r.member_read.<P, bool>(&p, m) { total = total + 100 }\n\
            \x20   }\n\
            \x20   i = i + 1\n\
            \x20 }\n\
            \x20 return total\n\
             }\n",
            118,
        ),
        // An overload set, end to end: one name for three functions, a call
        // picking by argument type and by arity, and each member emitted under
        // its own name. 2 + 20 + 7.
        (
            "show_i :: func (a: i32) -> i32 { return a + 1 }\n\
             show_b :: func (a: bool) -> i32 { if a { return 20 }\n return 30 }\n\
             show_2 :: func (a: i32, b: i32) -> i32 { return a + b }\n\
             show :: func { show_i, show_b, show_2 }\n\
             main :: func () -> i32 { return show(1) + show(true) + show(3, 4) }\n",
            29,
        ),
        // And a generic overload beside a concrete one, and two generic ones
        // told apart by their bounds: the concrete wins for an `i32`, and a
        // type with only one of the two bounds picks the overload that asks
        // for it. 2 + 1 + 20.
        (
            "{ Eq } :: import <core/cmp>\n\
             { Display, Buf } :: import <core/fmt>\n\
             Only :: struct { n: i32 }\n\
             impl Eq for Only { eq :: func (self: Only, rhs: Only) -> bool { return true } }\n\
             pick_any :: func <T> (a: T) -> i32 { return 1 }\n\
             pick_i :: func (a: i32) -> i32 { return 2 }\n\
             pick :: func { pick_any, pick_i }\n\
             kind_eq :: func <T: Eq> (a: T) -> i32 { return 20 }\n\
             kind_show :: func <T: Display> (a: T) -> i32 { return 30 }\n\
             kind :: func { kind_eq, kind_show }\n\
             main :: func () -> i32 {\n\
            \x20 return pick(7) + pick(true) + kind(Only { n: 1 })\n\
             }\n",
            23,
        ),
        // `Any`, over the `{ data, vtable }` pair that already existed: a
        // blanket impl answers `type_id_of` through the vtable the compiler
        // built for the trait object, and a downcast is that answer compared
        // against a constant. 12 + 5.
        (
            "r :: import <core/reflect>\n\
             { Any } :: import <core/reflect>\n\
             P :: struct { n: i32 }\n\
             main :: func () -> i32 {\n\
            \x20 let p: P := P { n: 12 }\n\
            \x20 let x: i32 := 5\n\
            \x20 let d: *dyn Any := &p\n\
            \x20 let e: *dyn Any := &x\n\
            \x20 if d.type_id_of() != r.type_id.<P>() { return 1 }\n\
            \x20 if r.downcast.<i32>(d).match { .some(_) => true, .none => false } { return 2 }\n\
            \x20 return r.downcast.<P>(d).!.*.n + r.downcast.<i32>(e).!.*\n\
             }\n",
            17,
        ),
        // A user-declared `@attribute`, read back off the descriptor it was
        // written on. No expansion pass and no generated code: the value is a
        // constant in read-only data and the member points at it.
        (
            "r :: import <core/reflect>\n\
             @attribute Json :: struct { rename: str, skip: bool }\n\
             P :: struct {\n\
            \x20 @Json(rename: \"user_id\", skip: false) id: i32,\n\
            \x20 n: i64,\n\
             }\n\
             main :: func () -> i32 {\n\
            \x20 let info: r.TypeInfo := r.type_info.<P>()\n\
            \x20 if info.members[0].attrs.len() != 1 { return 1 }\n\
            \x20 if info.members[1].attrs.len() != 0 { return 2 }\n\
            \x20 let j: Json := r.attr_of.<Json>(info.members[0].attrs).!\n\
            \x20 if j.rename != \"user_id\" { return 3 }\n\
            \x20 if j.skip { return 4 }\n\
            \x20 return 7\n\
             }\n",
            7,
        ),
        // Every `Kind` arm the compiler has a type for, a tuple's positions as
        // members named `0` and `1`, a `distinct` described as the declaration
        // with its representation's description in the payload, and a pointer
        // payload that leads back to the type it sits in.
        (
            "r :: import <core/reflect>\n\
             Box :: struct <T> { item: T, n: u8 }\n\
             Color :: enum { Red, Green }\n\
             Meters :: distinct f64\n\
             Node :: struct { v: i32, next: *Node }\n\
             k :: func (t: r.TypeInfo) -> i32 {\n\
            \x20 return t.kind.match {\n\
            \x20   .Void => 1, .Bool => 2, .Int => 3, .Uint => 4, .Float => 5, .Ptr(_) => 6,\n\
            \x20   .Slice(_) => 7, .Array(_, _) => 8, .Tuple => 9, .Struct => 10, .Enum => 11,\n\
            \x20   .Distinct(_) => 12, _ => 0,\n\
            \x20 }\n\
             }\n\
             main :: func () -> i32 {\n\
            \x20 if k(r.type_info.<void>()) != 1 { return 1 }\n\
            \x20 if k(r.type_info.<bool>()) != 2 { return 2 }\n\
            \x20 if k(r.type_info.<i16>()) != 3 { return 3 }\n\
            \x20 if k(r.type_info.<u8>()) != 4 { return 4 }\n\
            \x20 if k(r.type_info.<f32>()) != 5 { return 5 }\n\
            \x20 if k(r.type_info.<*i32>()) != 6 { return 6 }\n\
            \x20 if k(r.type_info.<[]u8>()) != 7 { return 7 }\n\
            \x20 if k(r.type_info.<[3]u16>()) != 8 || r.type_info.<[3]u16>().size != 6 { return 8 }\n\
            \x20 if k(r.type_info.<Color>()) != 11 { return 9 }\n\
            \x20 let b: r.TypeInfo := r.type_info.<Box.<i64>>()\n\
            \x20 if k(b) != 10 || b.members.len() != 2 || b.members[1].offset != 8 { return 10 }\n\
            \x20 let t: r.TypeInfo := r.type_info.<(i32, f64)>()\n\
            \x20 if k(t) != 9 || t.members.len() != 2 { return 11 }\n\
            \x20 if t.members[1].name != \"1\" || t.members[1].offset != 8 { return 12 }\n\
            \x20 let m: r.TypeInfo := r.type_info.<Meters>()\n\
            \x20 if k(m) != 12 || m.members.len() != 0 { return 13 }\n\
            \x20 if m.kind.match { .Distinct(i) => k(i.*) != 5 || i.size != 8, _ => true } { return 15 }\n\
            \x20 let node: r.TypeInfo := r.type_info.<Node>()\n\
            \x20 if node.members[1].kind.match { .Ptr(p) => p.id != node.id, _ => true } { return 16 }\n\
            \x20 if r.type_info.<[3]u16>().kind.match { .Array(n, e) => n != 3 || e.size != 2, _ => true } { return 17 }\n\
            \x20 return 42\n\
             }\n",
            42,
        ),
        // A trait's default body calling another method of the trait on
        // `self`: instantiated once per implementing type, so `self.put` is
        // that type's `put` — through a static call (10) and through a vtable
        // slot the default fills (5 + 5 + 1 more on the same accumulator).
        (
            "Sink :: trait {\n\
            \x20 put :: func (self: *mut Self, n: i64) -> i64\n\
            \x20 twice :: func (self: *mut Self, n: i64) -> i64 { self.put(n); return self.put(n) }\n\
             }\n\
             Acc :: struct { total: i64 }\n\
             impl Sink for Acc {\n\
            \x20 put :: func (self: *mut Self, n: i64) -> i64 { self.total = self.total + n; return self.total }\n\
             }\n\
             main :: func () -> i32 {\n\
            \x20 let mut acc: Acc := Acc { total: 0 }\n\
            \x20 let a: i64 := acc.twice(5)\n\
            \x20 let d: *mut dyn Sink := &mut acc\n\
            \x20 return cast.<i32>(a + d.twice(5) + d.put(1))\n\
             }\n",
            51,
        ),
        // `member_dyn`: a blanket impl that walks a type's members at run time
        // and hands each one to *its own* impl through a trait object — a
        // concrete one for `i32` and `u8`, the blanket one again for a nested
        // struct and a tuple. 1 + 20 + 3·10 + 40 + 5·10.
        (
            "r :: import <core/reflect>\n\
             Sum :: trait { sum :: func (self: *Self) -> i64 }\n\
             member_sum :: #intrinsic(\"member_dyn\") func <T> (v: *T, m: r.Member) -> *dyn Sum\n\
             impl Sum for i32 { sum :: func (self: *Self) -> i64 { return cast.<i64>(self.*) } }\n\
             impl Sum for u8 { sum :: func (self: *Self) -> i64 { return cast.<i64>(self.*) * 10 } }\n\
             impl <T> Sum for T {\n\
            \x20 sum :: func (self: *Self) -> i64 {\n\
            \x20   let t: r.TypeInfo := r.type_info.<T>()\n\
            \x20   let mut total: i64 := 0\n\
            \x20   let mut i: usize := 0\n\
            \x20   while i < t.members.len() {\n\
            \x20     total = total + member_sum.<T>(self, t.members[i]).sum()\n\
            \x20     i = i + 1\n\
            \x20   }\n\
            \x20   return total\n\
            \x20 }\n\
             }\n\
             Inner :: struct { a: i32, b: u8 }\n\
             Outer :: struct { x: i32, inner: Inner, y: (i32, u8) }\n\
             main :: func () -> i32 {\n\
            \x20 let o: Outer := Outer { x: 1, inner: Inner { a: 20, b: 3 }, y: .{ 40, 5 } }\n\
            \x20 return cast.<i32>(o.sum())\n\
             }\n",
            141,
        ),
        // An enum's variants, described: their names, their tags, whether the
        // payload was written positionally, and payload members that go into
        // the checked read exactly as a struct's do because their offsets are
        // from the start of the *value*. The indexes count across the whole
        // enum, which is what `member_dyn` over one needs. 7 + 35.
        (
            "r :: import <core/reflect>\n\
             E :: enum { None, Code(i32), Named { name: str, n: u8 } }\n\
             main :: func () -> i32 {\n\
            \x20 let info: r.TypeInfo := r.type_info.<E>()\n\
            \x20 if info.variants.len() != 3 { return 1 }\n\
            \x20 if info.variants[0].name != \"None\" { return 2 }\n\
            \x20 if info.variants[0].payload.len() != 0 { return 3 }\n\
            \x20 if info.variants[1].name != \"Code\" { return 4 }\n\
            \x20 if info.variants[1].tuple == false { return 5 }\n\
            \x20 if info.variants[2].tuple { return 6 }\n\
            \x20 if info.variants[2].payload.len() != 2 { return 7 }\n\
            \x20 if info.variants[2].payload[1].name != \"n\" { return 8 }\n\
            \x20 if info.variants[1].payload[0].index != 0 { return 9 }\n\
            \x20 if info.variants[2].payload[0].index != 1 { return 10 }\n\
            \x20 if info.variants[2].payload[1].index != 2 { return 11 }\n\
            \x20 if r.type_info.<i32>().variants.len() != 0 { return 12 }\n\
            \x20 let v: E := .Code(7)\n\
            \x20 if r.variant_tag.<E>(&v) != 1 { return 13 }\n\
            \x20 let got: r.Variant := r.variant_of.<E>(&v).!\n\
            \x20 if got.name != \"Code\" || got.index != 1 { return 14 }\n\
            \x20 return r.member_read.<E, i32>(&v, got.payload[0]) + 35\n\
             }\n",
            42,
        ),
        // Explicit discriminants, end to end: a `match` switching on the tags
        // the program chose rather than on positions, the implicit numbering
        // continuing from the last written one, and a negative discriminant —
        // which makes the tag a *signed* byte, so `variant_of` finding `bad`
        // is the sign extension and the descriptor's `u64` agreeing. 5 + 37.
        (
            "r :: import <core/reflect>\n\
             E :: enum { ok = 0, io = 5, again, bad = -1 }\n\
             code :: func (e: E) -> i32 {\n\
            \x20 return e.match { .ok => 0, .io => 5, .again => 6, .bad => -1 }\n\
             }\n\
             main :: func () -> i32 {\n\
            \x20 let again: E := .again\n\
            \x20 if r.variant_tag.<E>(&again) != 6 { return 1 }\n\
            \x20 let got: r.Variant := r.variant_of.<E>(&again).!\n\
            \x20 if got.name != \"again\" || got.index != 2 || got.tag != 6 { return 2 }\n\
            \x20 let bad: E := .bad\n\
            \x20 if code(bad) != -1 { return 3 }\n\
            \x20 if r.variant_of.<E>(&bad).!.name != \"bad\" { return 4 }\n\
            \x20 if r.type_info.<E>().size != 1 { return 5 }\n\
            \x20 let io: E := .io\n\
            \x20 return code(io) + 37\n\
             }\n",
            42,
        ),
        // `member_dyn` over an **enum**: the table it indexes holds one vtable
        // per payload member of every variant, flattened in variant order, so
        // the descriptor a `variant_of` handed back reaches its own impl. 3 + 4
        // through `u8`, then 5 through `i32`, which counts ten times.
        (
            "r :: import <core/reflect>\n\
             Sum :: trait { sum :: func (self: *Self) -> i64 }\n\
             member_sum :: #intrinsic(\"member_dyn\") func <T> (v: *T, m: r.Member) -> *dyn Sum\n\
             impl Sum for i32 { sum :: func (self: *Self) -> i64 { return cast.<i64>(self.*) * 10 } }\n\
             impl Sum for u8 { sum :: func (self: *Self) -> i64 { return cast.<i64>(self.*) } }\n\
             E :: enum { None, Code(i32), Pair(u8, u8) }\n\
             main :: func () -> i32 {\n\
            \x20 let v: E := .Pair(3, 4)\n\
            \x20 let va: r.Variant := r.variant_of.<E>(&v).!\n\
            \x20 let mut total: i64 := 0\n\
            \x20 let mut i: usize := 0\n\
            \x20 while i < va.payload.len() {\n\
            \x20   total = total + member_sum.<E>(&v, va.payload[i]).sum()\n\
            \x20   i = i + 1\n\
            \x20 }\n\
            \x20 let w: E := .Code(5)\n\
            \x20 let wa: r.Variant := r.variant_of.<E>(&w).!\n\
            \x20 return cast.<i32>(total + member_sum.<E>(&w, wa.payload[0]).sum())\n\
             }\n",
            57,
        ),
        // `Debug`, which every type has: concrete impls for the scalars and
        // text, and a blanket one that reads the description for everything
        // else — a struct by its members, a tuple by its positions, an enum by
        // the variant it holds, a `distinct` by what it is distinct from. The
        // quoting is the half `Display` does not do.
        (
            "fmt :: import <core/fmt>\n\
            { Debug } :: import <core/fmt>\n\
            E :: enum { None, Code(i32), Named { name: str, n: u8 } }\n\
            P :: struct { x: i32, s: str, inner: (u8, bool) }\n\
            Meters :: distinct i32\n\
            show :: func <T: Debug> (v: *T) -> str {\n\
            \x20   let mut b: fmt.Buf := fmt.start()\n\
            \x20   v.debug(&mut b)\n\
            \x20   return fmt.end(&mut b)\n\
            }\n\
            main :: func () -> i32 {\n\
            \x20   let a: E := .Code(7)\n\
            \x20   if show.<E>(&a) != \"E.Code(7)\" { return 1 }\n\
            \x20   let b: E := .None\n\
            \x20   if show.<E>(&b) != \"E.None\" { return 2 }\n\
            \x20   let c: E := .Named { name: \"hi\\n\", n: 3 }\n\
            \x20   if show.<E>(&c) != \"E.Named { name: \\\"hi\\\\n\\\", n: 3 }\" { return 3 }\n\
            \x20   let p: P := P { x: -2, s: \"a\\\"b\", inner: .{ 1, true } }\n\
            \x20   if show.<P>(&p) != \"P { x: -2, s: \\\"a\\\\\\\"b\\\", inner: (1, true) }\" { return 4 }\n\
            \x20   let m: Meters := cast.<Meters>(9)\n\
            \x20   if show.<Meters>(&m) != \"9\" { return 5 }\n\
            \x20   let ch: char := 'q'\n\
            \x20   if show.<char>(&ch) != \"'q'\" { return 6 }\n\
            \x20   let o: Option.<u8> := .some(4)\n\
            \x20   if show.<Option.<u8>>(&o) != \"Option.some(4)\" { return 7 }\n\
            \x20   return 42\n\
            }\n",
            42,
        ),
        // The write half of the checked read, `member_of`, an `@attribute` on
        // the *type* rather than a member, and a `*dyn reflect.Any` whose trait
        // is named only through the namespace. 40 + 2.
        (
            "r :: import <core/reflect>\n\
             @attribute Tag :: struct { n: i32 }\n\
             @Tag(n: 2)\n\
             P :: struct { x: i32, y: f64 }\n\
             Q :: struct { q: i8 }\n\
             main :: func () -> i32 {\n\
            \x20 let mut p: P := P { x: 1, y: 0.5 }\n\
            \x20 let y: r.Member := r.member_of.<P>(\"y\").!\n\
            \x20 r.member_write.<P, f64>(&mut p, y, 4.0)\n\
            \x20 if p.y != 4.0 { return 1 }\n\
            \x20 if r.member_of.<P>(\"w\").match { .some(_) => true, .none => false } { return 2 }\n\
            \x20 let a: *dyn r.Any := &p\n\
            \x20 if r.downcast.<Q>(a).match { .some(_) => true, .none => false } { return 3 }\n\
            \x20 let tag: Tag := r.attr_of.<Tag>(r.type_info.<P>().attrs).!\n\
            \x20 return cast.<i32>(r.downcast.<P>(a).!.*.y) * 10 + tag.n\n\
             }\n",
            42,
        ),
        // **A `for` loop runs its body.** `core`'s `Iterator` impls for a range
        // and for a slice were stubs answering `.none`, so every `for` in
        // every program ran zero times and said nothing — which is the worst
        // shape a bug can have. The element type is inferred from the *body*
        // here, which is what the single `impl <T: Step> Iterator for Range`
        // buys: a set of impls per integer family would have to choose one
        // before the body was read, and the literal would settle on `isize`.
        //
        // `250..=255` over a `u8` is the case the inclusive range is written
        // the way it is for: stepping past the last element would compute
        // `255 + 1` and trap. 6 + 6 + 12 + 100.
        (
            "{ make } :: import <core/mem>\n             main :: func () -> i32 {\n            \x20 let mut total: i32 := 0\n            \x20 for x in 0..<4 { total = total + x }\n            \x20 let mut n: usize := 0\n            \x20 for k in 1..=3 { n = n + k }\n            \x20 let xs: []mut i32 := make.<[]i32>(4)\n            \x20 for i in 0..<4 { xs[i] = cast.<i32>(i) * 2 }\n            \x20 let mut sum: i32 := 0\n            \x20 for v in cast.<[]i32>(xs) { sum = sum + v }\n            \x20 let mut top: u8 := 0\n            \x20 for b in 250..=255 { top = b }\n            \x20 for z in 5..<5 { sum = sum + 1000 }\n            \x20 if top != 255 { return 1 }\n            \x20 return total + cast.<i32>(n) + sum + 100\n             }\n",
            124,
        ),
        // **`.?` carries the error out.** The `from_residual` it desugars to is
        // a static trait call, and the generic arguments recorded for it were
        // the *trait's* — one — where `impl <T, E> FromResidual.<E> for
        // Result.<T, E>` has two. `T` was left unbound and the rebuilt error
        // lowered to `undef`, so every propagated error was garbage. Across two
        // different `Result` types, with a struct payload, which is the shape
        // `std` uses everywhere.
        (
            "E :: struct { op: str, code: i32 }\n             inner :: func () -> Result.<i32, E> { return .err(E { op: \"open\", code: 7 }) }\n             outer :: func () -> Result.<[]u8, E> {\n            \x20 let v: i32 := inner().?\n            \x20 return .ok(\"x\".as_bytes())\n             }\n             main :: func () -> i32 {\n            \x20 return outer().match {\n            \x20   .ok(_) => 0,\n            \x20   .err(e) => { if e.op != \"open\" { return 1 }; return e.code },\n            \x20 }\n             }\n",
            7,
        ),
        // `comptime for`, unrolled: four copies of the body, each typed on its
        // own, and the loop variable a compile-time constant — which is what
        // lets `[i]u8` be a different type in each. 0+1+2+3, then 1+1+2+2+3+3.
        (
            "{ size_of } :: import <core/mem>\n\
             main :: func () -> i32 {\n\
            \x20 let mut total: i32 := 0\n\
            \x20 comptime for i in 0..<4 { total = total + i }\n\
            \x20 let mut n: usize := 0\n\
            \x20 comptime for k in 1..=3 {\n\
            \x20   let a: [k]u8 := .{ 0; k }\n\
            \x20   n = n + a.len() + size_of.<[k]u8>()\n\
            \x20 }\n\
            \x20 comptime for z in 5..<5 { n = n + 1000 }\n\
            \x20 return total + cast.<i32>(n)\n\
             }\n",
            18,
        ),
        // The other `comptime` forms, and typed member access: each copy of
        // the loop reads its own member at its own type, the dead branch and
        // the dead arm are never compiled, and an array and a constant-bounded
        // range unroll like a literal one. 7 + 1 + 100 (members), 3 (names),
        // 60 (array), 3 (range), 10 (match), 2 (if).
        (
            "{ type_info } :: import <core/reflect>
             S :: struct { a: u8, b: i64, c: bool }
             Mode :: enum { fast, slow }
             N :: 1 + 2
             VALS :: ([3]i64 { 10, 20, 30 })
             main :: func () -> i32 {
              let s := S { a: 7, b: 100, c: true }
              let mut t: i64 := 0
              comptime for m in type_info.<S>().members {
                comptime if m.name == \"c\" { if s.[m] { t = t + 1 } } else { t = t + cast.<i64>(s.[m]) }
                t = t + cast.<i64>(m.name.len())
              }
              comptime for v in VALS { t = t + v }
              comptime for i in 0..<N { t = t + 1 }
              comptime match Mode.slow { .fast => { t = t + nothing }, .slow => { t = t + 10 } }
              let w: i64 := comptime if N > 2 { 2 } else { 0 }
              return cast.<i32>(t + w)
             }
",
            186,
        ),
        // A call through a bound on a method taking `self: *Self` reaches the
        // concrete impl rather than a blanket one at `T = *bool`, and the
        // `int.<N>` and `uint.<N>` impls of one trait are two functions rather
        // than one symbol. 4 + 16 + 32.
        (
            "Tag :: trait { tag :: func (self: *Self) -> i32 }\n\
             impl <T> Tag for T { tag :: func (self: *Self) -> i32 { return 1 } }\n\
             impl Tag for bool { tag :: func (self: *Self) -> i32 { return 4 } }\n\
             Sign :: trait { sign :: func (self: *Self) -> i32 }\n\
             impl <const N: u16> Sign for int.<N> { sign :: func (self: *Self) -> i32 { return 16 } }\n\
             impl <const N: u16> Sign for uint.<N> { sign :: func (self: *Self) -> i32 { return 32 } }\n\
             tag_of :: func <T: Tag> (x: T) -> i32 { return x.tag() }\n\
             sign_of :: func <T: Sign> (x: T) -> i32 { return x.sign() }\n\
             main :: func () -> i32 {\n\
            \x20 return tag_of(true) + sign_of(cast.<i8>(1)) + sign_of(cast.<u8>(1))\n\
             }\n",
            52,
        ),
        // A slice constant is a view of an array of its own, whatever its
        // elements are: text, numbers, or slices again. 2 + 3 + 6 + 3.
        (
            "NAMES: []str :: .{ \"ab\", \"cde\" }\n\
             NUMS: []i32 :: .{ 4, 5, 6 }\n\
             NESTED: [][]i32 :: .{ .{ 1 }, .{ 2, 3 } }\n\
             main :: func () -> i32 {\n\
            \x20 return cast.<i32>(NAMES.len() + NAMES[1].len()) + NUMS[2] + NESTED[1][1]\n\
             }\n",
            14,
        ),
        // An **anonymous struct** (§3.8), in every position one can be written:
        // an annotation, a parameter, a return type, a field of a named struct,
        // and none at all — `.{ ... }` with nothing to type it is a value of the
        // anonymous struct whose fields are the ones written. Plus both
        // conversions §3.8 names: the implicit anonymous→named one, and the
        // explicit `cast` back. 3 + 9 + 5 + 4 + 5 + 7.
        (
            "P :: struct { x: i32, y: i32 }\n\
             Box :: struct { inner: struct { n: i32 } }\n\
             take :: func (p: P) -> i32 { return p.x + p.y }\n\
             anon :: func (a: struct { x: i32, y: i32 }) -> i32 { return a.x - a.y }\n\
             ret :: func () -> struct { n: i32 } { return .{ n: 5 } }\n\
             main :: func () -> i32 {\n\
            \x20 let a := .{ x: 7, y: 2 }\n\
            \x20 let p: P := a\n\
            \x20 let q := cast.<struct { x: i32, y: i32 }>(p)\n\
            \x20 let b: Box := .{ inner: .{ n: 4 } }\n\
            \x20 let s: struct { x: i32, y: i32 } := .{ y: 2, x: 7 }\n\
            \x20 return take(.{ x: 1, y: 2 }) + take(p) + anon(q) + b.inner.n + ret().n + s.x\n\
             }\n",
            33,
        ),
        // **Writing through more than one level of indexing.** Reading
        // `g[1][2]` always worked and so did `g[1] = ...`; only the nested
        // write failed, because typing the inner index handed back the variable
        // its `Index.Output` projection would solve to and the write was sent
        // to `IndexMut` — which the built-in sequences deliberately do not
        // implement. Arrays three deep, slices of slices, and a read-modify-
        // write that is both sides at once. 9 + 4 + 3.
        (
            "{ make } :: import <core/mem>\n\
             main :: func () -> i32 {\n\
            \x20 let mut g: [2][2][2]i32 := .{ .{ .{ 0; 2 }; 2 }; 2 }\n\
            \x20 g[1][0][1] = 9\n\
            \x20 let mut s: []mut []mut i32 := make.<[][]mut i32>(2)\n\
            \x20 s[0] = make.<[]i32>(2)\n\
            \x20 s[1] = make.<[]i32>(2)\n\
            \x20 s[1][0] = 4\n\
            \x20 let mut a: [2][2]i32 := .{ .{ 0; 2 }; 2 }\n\
            \x20 a[0][1] = a[0][1] + 3\n\
            \x20 return g[1][0][1] + s[1][0] + a[0][1]\n\
             }\n",
            16,
        ),
        // **A bounded type parameter coerces to its trait object.** `&a` where
        // `impl T for A` always did; the same coercion from a parameter that the
        // trait bounds did not, because the search was for an *impl* and a
        // parameter has none — the bound is the promise that stands in for one,
        // and monomorphization builds a vtable per instantiation from it. Two
        // instantiations, and the `*mut X` direction. 3 + 40 + 40.
        (
            "T :: trait { v :: func (self: *Self) -> i32 }\n\
             call :: func (d: *dyn T) -> i32 { return d.v() }\n\
             wrap :: func <X: T> (x: *X) -> i32 { return call(x) }\n\
             mwrap :: func <X: T> (x: *mut X) -> i32 { return call(x) }\n\
             A :: struct { n: i32 }\n\
             B :: struct { m: i32 }\n\
             impl T for A { v :: func (self: *Self) -> i32 { return self.n } }\n\
             impl T for B { v :: func (self: *Self) -> i32 { return self.m * 10 } }\n\
             main :: func () -> i32 {\n\
            \x20 let a: A := .{ n: 3 }\n\
            \x20 let mut b: B := .{ m: 4 }\n\
            \x20 return wrap(&a) + wrap(&b) + mwrap(&mut b)\n\
             }\n",
            83,
        ),
        // **An associated type projected through a type parameter** (§5.4):
        // `T.Item`, which used to be "cannot resolve name". A bound's
        // associated types are parameters of the function too — one per
        // (parameter, associated type) — solved from the impl once a call site
        // says what `T` is, which is why two instantiations get two different
        // item types. `N.Inner.Item` is the same thing twice over, and the
        // pinned spelling `<Item = i32>` still means what it did. 30 + 4 + 21.
        (
            "Holder :: trait { Item :: type\n\
            \x20 get :: func (self: *Self) -> Self.Item }\n\
             Nest :: trait { Inner :: type: Holder\n\
            \x20 peel :: func (self: *Self) -> Self.Inner }\n\
             Ai :: struct { v: i32 }\n\
             Bu :: struct { v: u8 }\n\
             impl Holder for Ai { Item :: i32\n\
            \x20 get :: func (self: *Self) -> Self.Item { return self.v } }\n\
             impl Holder for Bu { Item :: u8\n\
            \x20 get :: func (self: *Self) -> Self.Item { return self.v } }\n\
             Outer :: struct { l: Ai }\n\
             impl Nest for Outer { Inner :: Ai\n\
            \x20 peel :: func (self: *Self) -> Self.Inner { return self.l } }\n\
             grab :: func <T: Holder> (t: *T) -> T.Item { return t.get() }\n\
             pinned :: func <T: Holder.<Item = i32>> (t: *T) -> i32 { return t.get() }\n\
             deep :: func <N: Nest> (n: *N) -> N.Inner.Item {\n\
            \x20 let mid := n.peel()\n\
            \x20 return mid.get()\n\
             }\n\
             main :: func () -> i32 {\n\
            \x20 let a: Ai := .{ v: 30 }\n\
            \x20 let b: Bu := .{ v: 4 }\n\
            \x20 let o: Outer := .{ l: .{ v: 21 } }\n\
            \x20 let x: i32 := grab(&a)\n\
            \x20 let y: u8 := grab(&b)\n\
            \x20 if pinned(&a) != 30 { return 1 }\n\
            \x20 return x + cast.<i32>(y) + deep(&o)\n\
             }\n",
            55,
        ),
        // **A repeat is a fill, not `n` operands.** `.{ 0; N }` used to be
        // written out element by element, which made the *compiler* do work
        // proportional to `N` — 50 000 took two seconds and a million never
        // finished. A uniform byte pattern is a `memset` and anything else is a
        // loop, both a fixed amount of LIR. The long array is here to be long;
        // the short ones check that the unrolled form still folds, and that a
        // repeat the fill cannot express (a four-byte element, a value that is
        // not a constant) still produces the right elements.
        (
            "seed :: func () -> i32 { return 5 }\n\
             main :: func () -> i32 {\n\
            \x20 let big: [100000]u8 := .{ 0; 100000 }\n\
            \x20 let ones: [64]u8 := .{ 1; 64 }\n\
            \x20 let wide: [100]i32 := .{ 3; 100 }\n\
            \x20 let run: [100]i32 := .{ seed(); 100 }\n\
            \x20 return cast.<i32>(big[99999]) + cast.<i32>(ones[63]) + wide[99] + run[99]\n\
             }\n",
            9,
        ),
        // `core/mem`'s bulk moves, and the `std` that is built on them: a
        // block copy between slices, a byte fill, and the `Vec` methods that
        // grow and copy through the same two instructions. 3 + 3 + 2 + 0.
        (
            "c :: import <std/collections>\n\
             m :: import <std/mem>\n\
             { make } :: import <core/mem>\n\
             main :: func () -> i32 {\n\
            \x20 let mut v := c.vec.from_slice.<i32>(.{ 1, 2, 3 })\n\
            \x20 v.push(4)\n\
            \x20 v.extend(.{ 5, 6 })\n\
            \x20 let dst: []mut i32 := make.<[]i32>(3)\n\
            \x20 let n := m.copy.<i32>(dst, v.as_slice())\n\
            \x20 v.fill(2)\n\
            \x20 let mut z := c.vec.from_slice.<i32>(.{ 9, 9 })\n\
            \x20 z.zero()\n\
            \x20 return dst[2] + cast.<i32>(n) + v.as_slice()[5] + z.as_slice()[1]\n\
             }\n",
            8,
        ),
    ] {
        links_and_runs(src, status);
    }
}

/// Compile `src` as `main` with `std`, link it and run it, expecting `status`.
fn links_and_runs(src: &str, status: i32) {
    {
        let mut session = Session::with_loader(Box::new(MemLoader::new().with("main", src)));
        // The host's target, which the program is linked and run on: `std`
        // declares what it calls per target (`std/os/libc.nest`).
        session.options.target = LlvmBackend::default()
            .target_info(None)
            .expect("the host resolves")
            .target();
        session.options.std_runtime = true;
        let file = session.load_entry("main").expect("entry loads");
        analyze(&mut session, file);
        assert!(!session.has_errors(), "{:#?}", session.diagnostics);
        let layouts = crate::ir::layout::Layouts::new(
            &session.defs,
            &session.ir_meta,
            &session.linked,
            session.options.target,
        );
        let program = crate::lir::lower(
            &session.defs,
            &session.ir_meta,
            &session.linked,
            &layouts,
            &session.options,
            &session.lang_items,
            &session.sources,
        );

        let dir = std::env::temp_dir().join("nestc-link-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let stem = format!("{:x}.{}", hash(src), unique());
        let object = dir.join(format!("{stem}.o"));
        let exe = dir.join(&stem);

        let mut backend = LlvmBackend::default();
        backend.target_info(None).expect("the host resolves");
        backend
            .emit_unit(program.unit(), OutputKind::Object, &object)
            .unwrap_or_else(|e| panic!("emitting:\n{e}"));
        crate::codegen::link::link(
            &[object],
            &exe,
            &crate::codegen::link::LinkOptions::default(),
        )
        .unwrap_or_else(|e| panic!("linking:\n{e}"));

        let ran = std::process::Command::new(&exe).status().expect("it runs");
        assert_eq!(ran.code(), Some(status), "{src:?} exited {ran}");
    }
}

/// **Reflection data is compile-time data.** The variable of a `comptime for`
/// over members is a constant, so its offset and size are numbers in a `::`
/// constant, and the description it reads at run time — attributes included,
/// whose values live in the comptime heap — is the one the evaluator built.
#[test]
fn reflection_data_is_known_while_compiling() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    for (src, status) in [
        // Offset plus size, per member: `a` 0 + 1, `b` 8 + 8, `c` 16 + 1 = 34;
        // and the same description read by two top-level constants.
        (
            "{ type_info } :: import <core/reflect>
             S :: struct { a: u8, b: i64, c: bool }
             OFF :: type_info.<S>().members[1].offset
             SIZE :: type_info.<S>().size
             main :: func () -> i32 {
              let mut t: usize := 0
              comptime for m in type_info.<S>().members {
                AT :: m.offset
                t = t + AT + m.size
              }
              if OFF != 8 { return 1 }
              if SIZE != 24 { return 2 }
              return cast.<i32>(t)
             }
",
            34,
        ),
        // A member's attributes, read at run time out of the constant the loop
        // variable is: the value behind `data` is frozen read-only data. The
        // kind of a pointer member points at its target's description.
        (
            "r :: import <core/reflect>
             @attribute Json :: struct { rename: str, skip: bool }
             Node :: struct {
              @Json(rename: \"value\", skip: false) v: i32,
              next: *Node,
             }
             main :: func () -> i32 {
              let mut t: i32 := 0
              comptime for m in r.type_info.<Node>().members {
                comptime if m.name == \"v\" {
                  let j: Json := r.attr_of.<Json>(m.attrs).!
                  if j.rename != \"value\" { return 1 }
                  t = t + 1
                } else {
                  m.kind.match {
                    .Ptr(p) => { if p.name != \"Node\" { return 2 }; t = t + 10 },
                    _ => { return 3 },
                  }
                }
              }
              return t
             }
",
            11,
        ),
        // The target is a constant too: only this host's arm is compiled, and
        // the others name functions that exist nowhere.
        (
            "{ OS } :: import <core/target>
             main :: func () -> i32 {
              return comptime match OS {
                .Linux => 1,
                .Macos => 2,
                .Windows => 3,
                _ => nowhere(),
              }
             }
",
            if cfg!(windows) {
                3
            } else if cfg!(target_os = "macos") {
                2
            } else {
                1
            },
        ),
    ] {
        links_and_runs(src, status);
    }
}

/// A `comptime if` / `comptime match` whose condition depends on a generic
/// parameter is decided per instantiation: each copy runs only the branch its
/// arguments choose.
#[test]
fn comptime_branches_are_decided_per_instantiation() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // width: 1 + 4 + 9; pick: 100 + 20 + 7; big: 30; dbl: 16; the member
    // offsets of `S`: 1 + 2; a concrete `size_of`: 3. Total 193.
    links_and_runs(
        "{ size_of } :: import <core/mem>
         { type_info } :: import <core/reflect>
         S :: struct { a: u8, b: i64 }
         twice :: #const func (n: usize) -> usize { return n * 2 }
         width :: func <T> () -> i32 {
          comptime if size_of.<T>() == 1 {
            return 1
          } else if size_of.<T>() == 4 {
            return 4
          } else {
            return 9
          }
         }
         pick :: func <const N: usize> () -> i32 {
          return comptime match N {
            0 => 100,
            1 | 2 => 20,
            n => cast.<i32>(n),
          }
         }
         big :: func <T> () -> bool {
          return comptime if type_info.<T>().size > 8 { true } else { false }
         }
         dbl :: func <T> () -> i32 {
          let mut r: i32 := 0
          comptime if twice(size_of.<T>()) == 16 { r = 16 }
          return r
         }
         main :: func () -> i32 {
          let mut t: i32 := 0
          t = t + width.<u8>() + width.<i32>() + width.<i64>()
          t = t + pick.<0>() + pick.<2>() + pick.<7>()
          if big.<S>() { t = t + 30 }
          if big.<u8>() { t = t + 50 }
          t = t + dbl.<i64>() + dbl.<u8>()
          comptime for m in type_info.<S>().members {
            comptime if m.offset == 0 { t = t + 1 } else { t = t + 2 }
          }
          comptime if size_of.<S>() == 16 { t = t + 3 }
          return t
         }
",
        193,
    );
    // `align_of` and `type_id`, compared with `==`: 8 + 1 + 100 + 0.
    links_and_runs(
        "{ align_of } :: import <core/mem>
         { type_id } :: import <core/reflect>
         al :: func <T> () -> i32 {
          return comptime if align_of.<T>() == 8 { 8 } else { 1 }
         }
         is_int :: func <T> () -> i32 {
          return comptime if type_id.<T>() == type_id.<i32>() { 100 } else { 0 }
         }
         main :: func () -> i32 {
          return al.<i64>() + al.<u8>() + is_int.<i32>() + is_int.<u8>()
         }
",
        109,
    );
}

/// A `comptime for` whose sequence needs types is unrolled per instantiation:
/// each copy of the body sees the loop variable as a constant.
#[test]
fn comptime_loops_are_unrolled_per_instantiation() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // sum: 0 + 1 + 2 + 3; lens: 100 + 1 + 2 + 3; bytes: 4 + 1; nested:
    // 0 + 1 + 2 + 3; gen: 0 + 10 + 20. Total 153.
    links_and_runs(
        "{ size_of } :: import <core/mem>
         sum :: func <const N: usize> () -> usize {
          let mut t: usize := 0
          comptime for i in 0..<N { t = t + i }
          return t
         }
         lens :: func <const N: usize> () -> usize {
          let mut t: usize := 0
          comptime for i in 1..=N {
            comptime if i == 1 { t = t + 100 }
            let buf: [i]u8 := .{ 0; i }
            t = t + buf.len()
          }
          return t
         }
         bytes :: func <T> () -> usize {
          let mut t: usize := 0
          comptime for _ in 0..<size_of.<T>() { t = t + 1 }
          return t
         }
         nested :: func <const N: usize> () -> usize {
          let mut t: usize := 0
          comptime for i in 0..<N { comptime for j in 0..<i { t = t + 1 } }
          return t
         }
         get :: func <const K: usize> () -> usize { return K * 10 }
         gen :: func <const N: usize> () -> usize {
          let mut t: usize := 0
          comptime for i in 0..<N { t = t + get.<i>() }
          return t
         }
         main :: func () -> i32 {
          let t := sum.<4>() + lens.<3>() + bytes.<i32>() + bytes.<u8>() + nested.<4>() + gen.<3>()
          return cast.<i32>(t)
         }
",
        153,
    );
    // info: 16; dbl: 2 * 2; brk: one per pass of the `while`, whose
    // `continue` the copies share; the loop in `main`: 16; table: 1 + 2 + 3.
    // Total 45.
    links_and_runs(
        "{ size_of } :: import <core/mem>
         { type_info } :: import <core/reflect>
         S :: struct { a: u8, b: i64 }
         twice :: #const func (n: usize) -> usize { return n * 2 }
         table :: #const func () -> [3]usize { return .{ 1, 2, 3 } }
         info :: func <T> () -> usize {
          let mut t: usize := 0
          comptime for i in 0..<type_info.<T>().size { t = t + 1 }
          return t
         }
         dbl :: func <T> () -> usize {
          let mut t: usize := 0
          comptime for i in 0..<twice(size_of.<T>()) { t = t + 1 }
          return t
         }
         brk :: func <const N: usize> () -> usize {
          let mut t: usize := 0
          let mut k: usize := 0
          while k < 3 {
            k = k + 1
            comptime for i in 0..<N {
              if i == 1 { continue }
              t = t + 1
            }
          }
          return t
         }
         main :: func () -> i32 {
          let mut t: usize := info.<S>() + dbl.<u16>() + brk.<3>()
          comptime for i in 0..<size_of.<S>() { t = t + 1 }
          comptime for x in table() { t = t + x }
          return cast.<i32>(t)
         }
",
        45,
    );
}

/// A `comptime for` over the members of a generic parameter reads, in each
/// copy, the member it names: `v.[m]` is that member for operators, casts,
/// comparisons, trait methods, generics it is passed to and writes.
#[test]
fn comptime_member_loops_read_each_member() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // p after bump: a 1 * 2 + 1 = 3, v.x 2 + 2 = 4, b 3 + 1 = 4.
    // sum_ints(p): 3 + 4 = 7; sum_ints(q): 10 + 20 = 30.
    // eq: p == p, q != q2: 100. weights(p): 1 + 10 + 1 = 12, sizes 4 + 4 + 1:
    // 9 * 2 = 18. plus.<V>: 5 + 6 = 11. Total 178.
    links_and_runs(
        "{ type_info } :: import <core/reflect>
         { Add } :: import <core/ops>
         { Eq } :: import <core/cmp>
         V :: struct { x: i32 }
         impl Add.<V> for V {
          Output :: V
          add :: func (self: Self, rhs: V) -> V { return V { x: self.x + rhs.x } }
         }
         impl Eq for V { eq :: func (self: Self, rhs: Self) -> bool { return self.x == rhs.x } }
         Weigh :: trait { weight :: func (self: Self) -> i64 }
         impl Weigh for i32 { weight :: func (self: Self) -> i64 { return 1 } }
         impl Weigh for u8 { weight :: func (self: Self) -> i64 { return 1 } }
         impl Weigh for V { weight :: func (self: Self) -> i64 { return 10 } }
         P :: struct { a: i32, v: V, b: u8 }
         Q :: struct(i64, u16)
         size :: func <U> (x: U) -> i64 { return cast.<i64>(type_info.<U>().size) }
         plus :: func <T: Add.<T, Output = T>> (a: T, b: T) -> T { return a + b }
         sum_ints :: func <T> (v: T) -> i64 {
          let mut t: i64 := 0
          comptime for m in type_info.<T>().members {
            comptime match m.kind {
              .Int | .Uint => { t = t + v.[m] },
              _ => {},
            }
          }
          return t
         }
         eq :: func <T> (a: T, b: T) -> bool {
          comptime for m in type_info.<T>().members {
            if a.[m] != b.[m] { return false }
          }
          return true
         }
         weights :: func <T> (v: T) -> i64 {
          let mut t: i64 := 0
          comptime for m in type_info.<T>().members {
            t = t + v.[m].weight() + size(v.[m]) * 2
          }
          return t
         }
         bump :: func <T> (p: *mut T) {
          comptime for m in type_info.<T>().members {
            comptime if m.offset == 0 {
              p.[m] = p.[m] * 2 + 1
            } else {
              p.[m] = p.[m] + p.[m]
            }
          }
         }
         main :: func () -> i32 {
          let mut p := P { a: 1, v: V { x: 2 }, b: 2 }
          bump(&mut p)
          let q := Q(10, 20)
          let mut t := sum_ints(p) + sum_ints(q)
          if eq(p, p) && !eq(q, Q(10, 21)) { t = t + 100 }
          t = t + weights(p) + cast.<i64>(plus(V { x: 5 }, V { x: 6 }).x)
          return cast.<i32>(t)
         }
",
        178,
    );
}

/// What a copy reaches from its member is the concrete member's too: fields
/// (nested, and written through a pointer), inherent methods (borrowing the
/// receiver, taking a literal as their parameter's type, and `core`'s
/// intrinsic `.len()`), unary operators, and two members of two loops in one
/// operator.
#[test]
fn comptime_member_loops_reach_through_each_member() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // fields(p): a 1 + 5 + 2 = 8, b 10 + 6 + 20 = 36: 44. writes: a.x 5,
    // b.x 14, both w.y 2. fields(p): a 5 + 2 + 10 = 17, b 14 + 2 + 28 = 44:
    // 61. unary: -7 + ~250u8 (5) + 100 = 98. dot: 2 * 4 + 3 * 5 = 23.
    // lens: 3 + 2 = 5. 44 + 61 + 98 + 23 + 5 - 205 = 26.
    links_and_runs(
        "{ type_info } :: import <core/reflect>
         W :: struct { y: i64 }
         V :: struct { x: i32, w: W }
         impl V {
          twice :: func (self: *Self) -> i32 { return self.x * 2 }
          bump :: func (self: *mut Self, by: i32) { self.x = self.x + by }
         }
         P :: struct { a: V, b: V }
         N :: struct { i: i32, k: u8, ok: bool }
         A :: struct { x: i32, y: i32 }
         B :: struct(i32, i32)
         fields :: func <T> (v: T) -> i64 {
          let mut t: i64 := 0
          comptime for m in type_info.<T>().members {
            t = t + cast.<i64>(v.[m].x) + v.[m].w.y + cast.<i64>(v.[m].twice())
          }
          return t
         }
         writes :: func <T> (p: *mut T) {
          comptime for m in type_info.<T>().members {
            p.[m].x = p.[m].x + 1
            p.[m].w.y = 2
            p.[m].bump(3)
          }
         }
         unary :: func <T> (v: T) -> i64 {
          let mut t: i64 := 0
          comptime for m in type_info.<T>().members {
            comptime match m.kind {
              .Int => { t = t + cast.<i64>(-v.[m]) },
              .Uint => { t = t + cast.<i64>(~v.[m]) },
              .Bool => { if !v.[m] { t = t + 100 } },
              _ => {},
            }
          }
          return t
         }
         L :: struct { xs: [3]i32, ys: []i32 }
         lens :: func <T> (v: T) -> usize {
          let mut t: usize := 0
          comptime for m in type_info.<T>().members { t = t + v.[m].len() }
          return t
         }
         dot :: func <T, U> (a: T, b: U) -> i64 {
          let mut t: i64 := 0
          comptime for m in type_info.<T>().members {
            comptime for n in type_info.<U>().members {
              comptime if m.index == n.index { t = t + cast.<i64>(a.[m] * b.[n]) }
            }
          }
          return t
         }
         main :: func () -> i32 {
          let mut p := P { a: V { x: 1, w: W { y: 5 } }, b: V { x: 10, w: W { y: 6 } } }
          let f0 := fields(p)
          writes(&mut p)
          let f1 := fields(p)
          let u := unary(N { i: 7, k: 250, ok: false })
          let d := dot(A { x: 2, y: 3 }, B(4, 5))
          let l := lens(L { xs: [_]i32 { 1, 2, 3 }, ys: [_]i32 { 4, 5 }[..] })
          return cast.<i32>(f0 + f1 + u + d + cast.<i64>(l) - 205)
         }
",
        26,
    );
}

/// `<trait Tr>` parameters: one function per trait passed, a method called
/// through the bound resolved in that trait, `dyn Tr` and passing it on.
#[test]
fn trait_generic_parameters_are_instantiated_per_trait() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // pick: A 1 + B 20; call: 4 + 1 and P 3 * 10; fwd: 10 + 1; dyn: 7 + 1
    // and P 2 * 10. 21 + 35 + 11 + 28 = 95.
    links_and_runs(
        "A :: trait { get :: func (self: *Self) -> i32 }
         B :: trait { get :: func (self: *Self) -> i32 }
         impl A for i32 { get :: func (self: *Self) -> i32 { return 1 } }
         impl B for i32 { get :: func (self: *Self) -> i32 { return 20 } }
         Show :: trait { show :: func (self: *Self) -> i32 }
         impl Show for i32 { show :: func (self: *Self) -> i32 { return self.* + 1 } }
         P :: struct { x: i32 }
         impl Show for P { show :: func (self: *Self) -> i32 { return self.x * 10 } }
         pick :: func <trait Tr, T: Tr> (x: *T) -> i32 { return x.get() }
         call :: func <trait Tr, T: Tr> (x: *T) -> i32 { return x.show() }
         fwd :: func <trait Tr, T: Tr> (x: *T) -> i32 { return call.<Tr, T>(x) }
         make :: func <trait Tr, T: Tr> (x: *T) -> *dyn Tr { return x }
         pass :: func <trait Tr> (d: *dyn Tr) -> *dyn Tr { return d }
         use_dyn :: func (d: *dyn Show) -> i32 { return d.show() }
         main :: func () -> i32 {
          let z: i32 := 0
          let four: i32 := 4
          let ten: i32 := 10
          let seven: i32 := 7
          let p := P { x: 3 }
          let q := P { x: 2 }
          let a := pick.<A, i32>(&z) + pick.<B, i32>(&z)
          let b := call.<Show, i32>(&four) + call.<Show, P>(&p)
          let c := fwd.<Show, i32>(&ten)
          let d := use_dyn(make.<Show, i32>(&seven)) + use_dyn(pass.<Show>(make.<Show, P>(&q)))
          return a + b + c + d
         }
",
        95,
    );
}

/// `<trait Tr>` parameters on types: a struct holding `*dyn Tr` per trait,
/// generic and concrete inherent impls calling through the trait objects, a
/// trait impl on the generic struct, a struct mixing trait and type
/// parameters, an enum with a trait parameter, and calls through a `*dyn Tr`
/// whose trait is a parameter.
#[test]
fn trait_generic_parameters_on_types_are_instantiated_per_trait() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let src = format!(
        "{{ type_info }} :: import <core/reflect>
{}
impl <trait Tr> Pair.<Tr> {{
  each :: func (self: *Self) -> i32 {{
    let all: [2]*dyn Tr := .{{ self.a, self.b }}
    let mut n: i32 := call_one.<Tr>(all[0])
    let mut i: usize := 1
    while i < 2 {{
      n = n + all[i].show()
      i = i + 1
    }}
    return n
  }}
}}
call_one :: func <trait Tr> (d: *dyn Tr) -> i32 {{ return d.show() }}
via :: func <trait Tr> (d: *dyn Tr) -> i32 {{ return d.twice() }}
main :: func () -> i32 {{
  let n: i32 := 3
  let p := P {{ x: 2 }}
  let s := Pair.<Show> {{ a: &n, b: &p }}
  let t := Pair.<Twice> {{ a: &n, b: &n }}
  let h := Held.<Show, i32> {{ item: 1, d: &p }}
  let dn: *dyn Show := &n
  let m: Maybe.<Show> := .Some(dn)
  let k := m.match {{ .Some(d) => d.show(), .None => 0 }}
  // sum 4 + 20; first 4; twice 6; trait impl 1000; held 20; enum 4; each 24;
  // via 6; the name `Pair.<Twice>` is 12 bytes.
  let name: i32 := cast(type_info.<Pair.<Twice>>().name.len())
  return s.sum() + use_show(s.first()) + use_twice(t.first()) + s.show() + use_show(h.get()) + k + s.each() + via.<Twice>(t.first()) - 1000 + name - 12
}}
",
        crate::sema::tests::TRAIT_GENERIC_STRUCT
    );
    links_and_runs(&src, 88);
}

/// Inside a type dependent `comptime` body a value of a generic parameter's
/// type is checked per instantiation: operators, literals, fields and methods
/// on a plain `T` work in the copies that keep them, a function may return
/// only from its arms, and an arm a copy drops is never checked.
#[test]
fn comptime_bodies_are_checked_per_instantiation() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // bump: 41 + 1 = 42, 1.5 * 2 = 3; len_of: 5 + 0; xof: 5 + 7;
    // zero: 0 + 1.5 * 2 = 3. Total 65.
    links_and_runs(
        "{ type_info, type_id } :: import <core/reflect>
         P :: struct { x: i32, y: i32 }
         bump :: func <T> (v: T) -> T {
          comptime match type_info.<T>().kind {
            .Int => { return v + 1 },
            .Float => { return v * 2.0 },
            _ => { return v },
          }
         }
         len_of :: func <T> (v: T) -> usize {
          comptime if type_id.<T>() == type_id.<str>() {
            return v.len()
          } else {
            return 0
          }
         }
         xof :: func <T> (v: T) -> i32 {
          comptime if type_id.<T>() == type_id.<P>() {
            return v.x
          }
          return 7
         }
         zero :: func <T> () -> T {
          comptime match type_info.<T>().kind {
            .Int => { return 0 },
            _ => { return 1.5 },
          }
         }
         main :: func () -> i32 {
          let a := bump(cast.<i32>(41))
          let b := bump(1.5)
          let c := len_of(\"hello\")
          let d := len_of(3)
          let e := xof(P { x: 5, y: 6 }) + xof(true)
          let z := zero.<i32>() + cast.<i32>(zero.<f64>() * 2.0)
          return a + cast.<i32>(b) + cast.<i32>(c + d) + e + z
         }
",
        65,
    );
    // Nested forms (a member loop and a `comptime if` inside a kind match),
    // a value handed to a bounded generic and to a function taking `i64`,
    // fields written through a `*mut T`, and a method through it.
    // sum(p): 1 + 2 + 20 = 23; sum(5): 5; sum(true): 0; ptr: x 101,
    // y 1010. 23 + 5 + 101 + 1010 - 1100 = 39.
    links_and_runs(
        "{ type_info, type_id } :: import <core/reflect>
         { size_of } :: import <core/mem>
         P :: struct { x: i32, y: i32 }
         Show :: trait { show :: func (self: Self) -> i32 }
         impl Show for P { show :: func (self: Self) -> i32 { return self.x * 10 } }
         twice :: func <U: Show> (u: U) -> i32 { return u.show() * 2 }
         takes :: func (n: i64) -> i64 { return n }
         sum :: func <T> (v: T) -> i64 {
          comptime match type_info.<T>().kind {
            .Struct => {
              let mut t: i64 := 0
              comptime for m in type_info.<T>().members {
                comptime if size_of.<T>() == 8 { t = t + cast.<i64>(v.[m]) }
              }
              return t + cast.<i64>(twice(v))
            },
            .Int => { return takes(v) },
            _ => { return 0 },
          }
         }
         ptr :: func <T> (p: *mut T) {
          comptime if type_id.<T>() == type_id.<P>() {
            p.x = p.x + 100
            p.y = p.show()
          }
         }
         main :: func () -> i32 {
          let mut p := P { x: 1, y: 2 }
          let a := sum(p)
          let b := sum(cast.<i64>(5)) + sum(true)
          ptr(&mut p)
          let mut n: i64 := 3
          ptr(&mut n)
          return cast.<i32>(a + b) + p.x + p.y - 1100
         }
",
        39,
    );
    // A closure, an array of `T`, local copies and an `else if` chain inside
    // the body: f(true) 1; f(P) 6 + 3 + 4; f(9) 10. Total 24.
    links_and_runs(
        "{ type_info, type_id } :: import <core/reflect>
         { size_of } :: import <core/mem>
         P :: struct { x: i32 }
         f :: func <T> (v: T) -> i32 {
          let mut r: i32 := 0
          comptime if size_of.<T>() == 1 {
            r = 1
          } else if type_id.<T>() == type_id.<P>() {
            let g := func (p: T) -> i32 { return p.x * 2 }
            r = g(v)
            let arr: [2]T := .{ v, v }
            r = r + arr[1].x
            let mut w := v
            w.x = w.x + 1
            r = r + w.x
          } else {
            let mut u := v
            u = u + 1
            r = cast.<i32>(u)
          }
          return r
         }
         main :: func () -> i32 {
          return f(true) + f(P { x: 3 }) + f(cast.<i64>(9))
         }
",
        24,
    );
}

/// Every value whose type involves a generic parameter is checked per copy
/// inside a type dependent body — a `W.<T>`, a `(T, i32)`, an `Option.<T>` —
/// so a method only one instantiation has is callable where that copy keeps
/// it; what leaves a body is typed generically again; a `Self` result of a
/// method a `distinct` type inherits is the distinct type.
#[test]
fn comptime_bodies_check_generic_values_per_instantiation() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // f(W.<bool>): 2 + 3 + 100 + 1 + 1 = 107; f(W.<i32>): 4 + 5 + 6 + 6 + 6 +
    // 7 = 34; g(W.<i32>): 6 + 6 + 4 = 16; g(W.<bool>): 0 + 1 = 1. Total 158.
    links_and_runs(
        "{ type_id } :: import <core/reflect>
         W :: struct <T> { a: T, n: i32 }
         impl <T> W.<T> { get :: func (self: Self) -> T { return self.a } }
         impl W.<bool> { flag :: func (self: Self) -> i32 { return 100 } }
         f :: func <T> (w: W.<T>, t: (T, i32), o: Option.<T>) -> i32 {
          let mut r: i32 := w.n + t.1
          comptime if type_id.<T>() == type_id.<bool>() {
            r = r + w.flag()
            if w.get() { r = r + 1 }
            if t.0 { r = r + 1 }
          } else if type_id.<T>() == type_id.<i32>() {
            r = r + w.get() + t.0 + w.a
            r = r + o.match { .some(x) => x + 1, .none => 0 }
          }
          return r
         }
         g :: func <T> (w: W.<T>) -> i32 {
          let leaving := comptime if type_id.<T>() == type_id.<i32>() { w.get() } else { w.a }
          let n := comptime if type_id.<T>() == type_id.<i32>() { w.n } else { 0 }
          let same := comptime if type_id.<T>() == type_id.<i32>() { w } else { w }
          let mut r: i32 := n + same.n
          comptime if type_id.<T>() == type_id.<i32>() { r = r + leaving }
          return r
         }
         main :: func () -> i32 {
          let a := f(W.<bool> { a: true, n: 2 }, .{ true, 3 }, .none)
          let b := f(W.<i32> { a: 6, n: 4 }, .{ 6, 5 }, .some(6))
          let c := g(W.<i32> { a: 4, n: 6 })
          let d := g(W.<bool> { a: false, n: 1 })
          return a + b + c + d
         }
",
        158,
    );
    // An inherited `Self` method on a `distinct` type: its result is the
    // distinct type in the copy, so it passes where a `Q` is wanted.
    // h(Q{3}): 6; h(5): 5. Total 11.
    links_and_runs(
        "{ type_id } :: import <core/reflect>
         P :: struct { x: i32 }
         impl P { dup :: func (self: Self) -> Self { return P { x: self.x * 2 } } }
         Q :: distinct P
         unq :: func (q: Q) -> i32 { return cast.<P>(q).x }
         h :: func <T> (v: T) -> i32 {
          comptime if type_id.<T>() == type_id.<Q>() {
            return unq(v.dup())
          } else {
            return 5
          }
         }
         main :: func () -> i32 {
          return h(cast.<Q>(P { x: 3 })) + h(true)
         }
",
        11,
    );
    // A record payload, bound by name in an arm decided per instantiation:
    // constants of the copy. cnt(true): 3 + 4 = 7; cnt(i64): 0.
    links_and_runs(
        "{ size_of } :: import <core/mem>
         S :: enum { Small { n: usize, k: usize }, Big }
         shape :: #const func (size: usize) -> S {
          if size == 1 { return .Small { n: 3, k: 4 } }
          return .Big
         }
         cnt :: func <T> (v: T) -> usize {
          comptime match shape(size_of.<T>()) {
            .Small { n, k: kk } => {
              let buf: [n]u8 := .{ 0; n }
              return buf.len() + kk
            },
            .Big => { return 0 },
          }
         }
         main :: func () -> i32 {
          return cast.<i32>(cnt(true) + cnt(cast.<i64>(1)))
         }
",
        7,
    );
}

/// A method generic beyond its receiver, and named and defaulted arguments,
/// on a value of a named generic type over `T` inside a type dependent body
/// (resolved generically, as outside one); a method only one instantiation
/// has still resolves per copy beside them. And a record payload binds by
/// field name, in a deferred arm and a runtime one alike.
#[test]
fn comptime_bodies_call_generic_methods_on_generic_values() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // f(W.<bool>{n: 2}): 2 + 8 (pick, size of i64) + (2 + 10) (add) + (2 +
    // 5) (add, by name) + 100 (flag) = 129; f(W.<i32>{n: 3}): 3 + 8 + 13 + 8
    // + (3 + 1) (tw.<i32>) = 36. Total 165.
    links_and_runs(
        "{ type_id } :: import <core/reflect>
         { size_of } :: import <core/mem>
         W :: struct <T> { a: T, n: i32 }
         impl <T> W.<T> {
          pick :: func <U> (self: Self, u: U) -> i32 { return cast.<i32>(size_of.<U>()) }
          add :: func (self: Self, k: i32 := 10, m: i32 := 0) -> i32 { return self.n + k + m }
          tw :: func <U> (self: Self, u: U) -> W.<U> { return W.<U> { a: u, n: self.n + 1 } }
         }
         impl W.<bool> { flag :: func (self: Self) -> i32 { return 100 } }
         f :: func <T> (w: W.<T>) -> i32 {
          let mut r: i32 := w.n
          comptime if type_id.<T>() == type_id.<bool>() {
            r = r + w.pick(cast.<i64>(7)) + w.add() + w.add(m: 5, k: 0)
            r = r + w.flag()
          } else {
            r = r + w.pick.<i64>(7) + w.add() + w.add(5)
            r = r + w.tw(1).n
          }
          return r
         }
         main :: func () -> i32 {
          return f(W.<bool> { a: true, n: 2 }) + f(W.<i32> { a: 6, n: 3 })
         }
",
        165,
    );
    // A record payload bound out of the variant's declaration order, by
    // name, and with a renamed and a skipped field. one(true): 4 * 10 + 3
    // + 4 = 47; one(i64): 0; the runtime `match`: 43. Total 90.
    links_and_runs(
        "{ size_of } :: import <core/mem>
         S :: enum { Small { n: usize, k: usize }, Big }
         shape :: #const func (size: usize) -> S {
          if size == 1 { return .Small { n: 3, k: 4 } }
          return .Big
         }
         one :: func <T> (v: T) -> usize {
          let x := comptime match shape(size_of.<T>()) {
            .Small { k, n } => k * 10 + n,
            .Big => 0,
          }
          let y := comptime match shape(size_of.<T>()) {
            .Small { k: a, n: _ } => {
              let buf: [a]u8 := .{ 0; a }
              buf.len()
            },
            .Big => 0,
          }
          return x + y
         }
         main :: func () -> i32 {
          let s: S := .Small { n: 3, k: 4 }
          let z := s.match { .Small { k, n } => k * 10 + n, .Big => 0 }
          return cast.<i32>(one(true) + one(cast.<i64>(1)) + z)
         }
",
        90,
    );
    // The same through a trait implemented for a type of another package
    // (`Option`), whose methods its namespace does not hold, beside a trait
    // method only `Option.<bool>` has. g(.some(10)) on i32: 1 + 1 + 3 + 2 +
    // 10 = 17; g(.none) on bool: 50. Total 67.
    links_and_runs(
        "{ type_id } :: import <core/reflect>
         Tr :: trait {
          gm :: func <U> (self: Self, u: U) -> i32
          dm :: func (self: Self, k: i32 := 3) -> i32
         }
         impl <T> Tr for Option.<T> {
          gm :: func <U> (self: Self, u: U) -> i32 { return 1 }
          dm :: func (self: Self, k: i32 := 3) -> i32 { return k }
         }
         Only :: trait { only :: func (self: Self) -> i32 }
         impl Only for Option.<bool> { only :: func (self: Self) -> i32 { return 50 } }
         g :: func <T> (o: Option.<T>, p: *Option.<T>) -> i32 {
          comptime if type_id.<T>() == type_id.<i32>() {
            return o.gm(true) + p.gm.<u8>(1) + o.dm() + o.dm(k: 2) + o.unwrap()
          } else {
            return o.only()
          }
         }
         main :: func () -> i32 {
          let a: Option.<i32> := .some(10)
          let b: Option.<bool> := .none
          return g(a, &a) + g(b, &b)
         }
",
        67,
    );
}

/// What an arm of a type dependent `comptime match` binds of a variant's
/// payload is a compile-time constant of each copy: an array length, a
/// generic argument, the scrutinee of a nested `comptime` form.
#[test]
fn comptime_match_payloads_are_constants() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // [3]i32: 3 + 3 + 100; [2]bool: 2; *i64: 8; *u8: 1; bool: 0. Total 117.
    links_and_runs(
        "{ type_info } :: import <core/reflect>
         get :: func <const K: usize> () -> usize { return K }
         info :: func <T> (v: T) -> usize {
          comptime match type_info.<T>().kind {
            .Array(n, elem) => {
              let buf: [n]u8 := .{ 0; n }
              comptime match elem.kind {
                .Int => { return buf.len() + get.<n>() + 100 },
                _ => { return buf.len() },
              }
            },
            .Ptr(inner) => {
              comptime if inner.size == 8 { return 8 } else { return 1 }
            },
            _ => { return 0 },
          }
         }
         main :: func () -> i32 {
          let a: [3]i32 := .{ 1, 2, 3 }
          let b: [2]bool := .{ true, false }
          let x: i64 := 1
          let y: u8 := 1
          return cast.<i32>(info(a) + info(b) + info(&x) + info(&y) + info(true))
         }
",
        117,
    );
}

/// **However many codegen units, one object.**
///
/// A unit is a unit of work (§11) — four of them is how four cores compile a
/// program — and nothing downstream should have to learn that a program is four
/// files today and three tomorrow. The parts are emitted separately and merged
/// with a partial link, and the merged object is a real one: it links and runs.
#[test]
#[cfg_attr(
    windows,
    ignore = "a partial link (`ld -r`) has no COFF equivalent yet"
)]
fn many_units_make_one_object() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let src = "add :: func (a: i32, b: i32) -> i32 { return a + b }\nmain :: func () -> i32 { return add(2, 3) }\n";

    let mut session = Session::with_loader(Box::new(MemLoader::new().with("main", src)));
    session.options.std_runtime = true;
    session.options.codegen_units = 4;
    let file = session.load_entry("main").expect("entry loads");
    analyze(&mut session, file);
    assert!(!session.has_errors(), "{:#?}", session.diagnostics);
    let layouts = crate::ir::layout::Layouts::new(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        session.options.target,
    );
    let program = crate::lir::lower(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        &layouts,
        &session.options,
        &session.lang_items,
        &session.sources,
    );
    assert!(program.units.len() > 1, "the split did not happen");

    // A directory of its own, because the assertion below is that **nothing
    // else** is in it: another test's artifacts in a shared one would read as
    // parts left behind.
    let stem = format!("{:x}.{}", hash(src), unique());
    // The process id is in the path because the directory outlives the run: the
    // same source hashes to the same name every time, and last run's executable
    // sitting there would read as a part left behind.
    let dir = std::env::temp_dir()
        .join(format!("nestc-merge-tests-{}", std::process::id()))
        .join(&stem);
    std::fs::create_dir_all(&dir).unwrap();
    let object = dir.join("prog.o");
    let exe = dir.join("prog");

    let mut backend = LlvmBackend::default();
    backend.target_info(None).expect("the host resolves");
    crate::driver::write_object(
        &mut backend,
        &program,
        Some(&object),
        "main.nest",
        true,
        &crate::codegen::link::LinkOptions::default(),
    )
    .unwrap_or_else(|e| panic!("emitting:\n{e}"));

    // One file, and the parts are not beside it.
    assert!(object.exists(), "no object");
    let strays: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != "prog.o")
        .collect();
    assert!(strays.is_empty(), "the parts were left behind: {strays:?}");

    crate::codegen::link::link(
        &[object],
        &exe,
        &crate::codegen::link::LinkOptions::default(),
    )
    .unwrap_or_else(|e| panic!("linking:\n{e}"));
    let ran = std::process::Command::new(&exe).status().expect("it runs");
    assert_eq!(ran.code(), Some(5), "the merged object ran wrong: {ran}");
}

/// **The `std` floor, as one program** (`design/toolchain.md` step 6).
///
/// The step is *done when* a Nest program reads a file, writes to stdout,
/// spawns a process and reads its arguments and environment — so that is one
/// program, run, with its output and its status both checked.
///
/// Every layer is in it: `core/c`'s types and `c.to_cstr`, the `nest_open`
/// shim, `sys`'s `errno` reading, `io`'s `Write` impl and its buffer-free
/// `print`, `fs`'s whole-file read, `process`'s `fork`/`execvp`/`waitpid`, and
/// the arguments the synthesized entry point now takes from the startup and
/// hands to the runtime. A failure anywhere shows up here as a status naming
/// the check that failed, which is why each one returns its own number.
///
/// On Windows, `true` is whichever is on `PATH` (Git for Windows has one), and
/// a program that is not found is `spawn`'s error rather than a status 127.
#[test]
fn the_std_floor_reads_writes_spawns_and_reads_its_arguments() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let dir = std::env::temp_dir().join("nestc-std-floor");
    std::fs::create_dir_all(&dir).unwrap();
    let scratch = dir.join(format!("floor.{}.txt", unique()));
    // Left over from an earlier run with a different `open` would defeat the
    // point: the program creates this itself.
    let _ = std::fs::remove_file(&scratch);

    let src = format!(
        "\
io :: import <std/io>
fs :: import <std/fs>
process :: import <std/os/process>
env :: import <std/os/env>
s :: import <std/text/str>
col :: import <std/collections>
{{ OS }} :: import <core/target>

PATH_OF: str :: \"{path}\"

windows :: func () -> bool {{ return OS.match {{ .Windows => true, _ => false }} }}

main :: func () -> i32 {{
  // Written, read back, and gone again.
  fs.write(PATH_OF, \"alpha\\nbeta\\n\".as_bytes()).match {{ .ok(_) => (), .err(_) => {{ return 1 }} }}
  fs.append(PATH_OF, \"gamma\\n\".as_bytes()).match {{ .ok(_) => (), .err(_) => {{ return 2 }} }}
  let text: str := fs.read_to_string(PATH_OF).match {{ .ok(t) => t, .err(_) => {{ return 3 }} }}
  if text != \"alpha\\nbeta\\ngamma\\n\" {{ return 4 }}
  if s.lines(text).len() != 3 {{ return 5 }}
  if fs.size(PATH_OF).match {{ .ok(n) => n, .err(_) => 0 }} != 17 {{ return 6 }}
  fs.remove(PATH_OF).match {{ .ok(_) => (), .err(_) => {{ return 7 }} }}
  if fs.exists(PATH_OF) {{ return 8 }}

  // A missing file is an error that says which file and why, not a trap.
  fs.read(\"/nest/no/such/file\").match {{
    .ok(_) => {{ return 9 }},
    .err(e) => {{ if e.not_found() == false {{ return 10 }} }},
  }}

  // Arguments: `argv[0]` plus the two this test passes.
  let args: []str := env.args()
  if args.len() != 3 {{ return 11 }}
  if args[1] != \"first\" {{ return 12 }}
  if args[2] != \"second\" {{ return 13 }}

  // The environment, read whole and by name.
  env.set(\"NEST_FLOOR\", \"set\").match {{ .ok(_) => (), .err(_) => {{ return 14 }} }}
  if env.get(\"NEST_FLOOR\").match {{ .some(v) => v, .none => \"\" }} != \"set\" {{ return 15 }}
  if env.get(\"NEST_DEFINITELY_UNSET\").match {{ .some(_) => true, .none => false }} {{ return 16 }}
  let mut seen: col.HashMap.<str, str> := col.hash_map.new.<str, str>()
  for v in env.vars() {{ seen.insert(v.name, v.value).match {{ .some(_) => (), .none => () }} }}
  if seen.contains(\"NEST_FLOOR\") == false {{ return 17 }}

  // A child process, run to completion, and one that does not exist.
  let ran: process.Status := process.run(\"true\", .{{ }}).match {{ .ok(st) => st, .err(_) => {{ return 18 }} }}
  if ran.ok() == false {{ return 19 }}
  process.run(\"nest_no_such_program\", .{{ }}).match {{
    .ok(st) => {{ if windows() || st.code() != 127 {{ return 21 }} }},
    .err(e) => {{ if windows() == false || e.not_found() == false {{ return 20 }} }},
  }}

  // And stdout, which is what the test reads back.
  io.println(\"the floor holds\")
  return 0
}}
",
        // A Nest string reads `\` as an escape; Windows takes `/` as well.
        path = scratch.to_string_lossy().replace('\\', "/")
    );

    // **The target has to be the host's**, and asking the backend is the only
    // way to know it: `Options::default` is a 64-bit Linux, which is a fallback
    // rather than an answer (`common::options`). Nothing above this test needed
    // the difference; `std` does, because `core/target.nest` is generated from
    // it and `std/libc` reads `OS` to decide which numbers this platform spells
    // its `open` flags with. Getting it wrong builds a program that opens files
    // with Linux's bits — on macOS, Linux's `O_APPEND` is `O_TRUNC`, so an
    // append emptied the file instead.
    let mut probe = LlvmBackend::default();
    let info = probe.target_info(None).expect("the host resolves");
    let mut session = Session::with_loader(Box::new(MemLoader::new().with("main", &src)));
    session.options.std_runtime = true;
    session.options.target = info.target();
    let file = session.load_entry("main").expect("entry loads");
    analyze(&mut session, file);
    assert!(!session.has_errors(), "{:#?}", session.diagnostics);
    let layouts = crate::ir::layout::Layouts::new(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        session.options.target,
    );
    let program = crate::lir::lower(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        &layouts,
        &session.options,
        &session.lang_items,
        &session.sources,
    );

    let stem = format!("{:x}.{}", hash(&src), unique());
    let object = dir.join(format!("{stem}.o"));
    let exe = dir.join(&stem);
    let mut backend = LlvmBackend::default();
    backend.target_info(None).expect("the host resolves");
    backend.configure(&session.options);
    backend
        .emit_unit(program.unit(), OutputKind::Object, &object)
        .unwrap_or_else(|e| panic!("emitting:\n{e}"));
    crate::codegen::link::link(
        &[object],
        &exe,
        &crate::codegen::link::LinkOptions::default(),
    )
    .unwrap_or_else(|e| panic!("linking:\n{e}"));

    let ran = std::process::Command::new(&exe)
        .args(["first", "second"])
        .output()
        .expect("it runs");
    assert_eq!(
        ran.status.code(),
        Some(0),
        "exited {}, stderr: {}",
        ran.status,
        String::from_utf8_lossy(&ran.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "the floor holds\n",
        "stdout"
    );
    // The program removed it; a leftover means `fs.remove` did nothing.
    assert!(!scratch.exists(), "the scratch file is still there");
}

/// Build `src` for the host, link it, run it, and hand back what it did.
///
/// The host target for the reason [`the_std_floor_reads_writes_spawns_and_reads_its_arguments`]
/// gives: anything reaching `std/libc` reads `OS` from it.
fn run_on_host(src: &str) -> std::process::Output {
    run_on_host_with(src, &[])
}

/// [`run_on_host`], as a **test binary**: the `@test` functions are what runs.
fn run_tests_on_host(src: &str) -> std::process::Output {
    run_on_host_in_mode(src, &[], &[], true, None, &[], false)
}

/// [`run_on_host`], built with `--no-std`: `core` alone, and whatever the
/// program claims in place of `std`'s runtime.
fn run_no_std_on_host(src: &str) -> std::process::Output {
    run_on_host_in_mode(src, &[], &[], false, None, &[], true)
}

/// [`run_on_host`], with the program's own stack limited to `bytes`.
///
/// How big a stack is, is the machine's business and not a program's — with one
/// exception, the test that is *about* reaching the end of one. Left to the
/// platform's default that test asserts about whatever the machine running the
/// suite was configured with: eight megabytes on a developer's, and enough more
/// than that on a CI runner that a recursion deep enough to overflow eight
/// returned cleanly there and the test failed. Setting the limit in the child
/// makes the depth that overflows a property of the test rather than of the
/// machine.
fn run_on_host_with_stack(src: &str, bytes: u64) -> std::process::Output {
    run_on_host_in_mode(src, &[], &[], false, Some(bytes), &[], false)
}

/// [`run_on_host`], with `-C` settings applied on top of the host's.
fn run_on_host_with(src: &str, settings: &[(&str, &str)]) -> std::process::Output {
    run_on_host_in(src, settings, &[])
}

/// [`run_on_host_with`], with variables added to the program's environment.
fn run_on_host_in(
    src: &str,
    settings: &[(&str, &str)],
    env: &[(&str, &str)],
) -> std::process::Output {
    run_on_host_in_mode(src, settings, env, false, None, &[], false)
}

/// How often a program that allocates hundreds of thousands of objects
/// collects under the stress hook: `NEST_GC_STRESS=1 cargo test` collecting at
/// every one of its allocations would take minutes.
const HEAVY_STRESS: u64 = 1000;

/// [`run_on_host_in`] for a program that allocates hundreds of thousands of
/// objects: with `NEST_GC_STRESS` set to collect more often than every
/// [`HEAVY_STRESS`]th allocation, it collects at every `HEAVY_STRESS`th
/// instead. Without the hook the program runs as it is.
fn run_heavy_on_host_in(src: &str, env: &[(&str, &str)]) -> std::process::Output {
    let every = HEAVY_STRESS.to_string();
    let mut env = env.to_vec();
    // Read as the runtime reads it: unset or empty is off, `0` is never, and
    // anything that is not a number is every allocation.
    let stressed = std::env::var("NEST_GC_STRESS")
        .ok()
        .filter(|s| !s.is_empty())
        .is_some_and(|s| {
            s.parse::<u64>()
                .map_or(true, |n| n != 0 && n < HEAVY_STRESS)
        });
    if stressed {
        env.push(("NEST_GC_STRESS", &every));
    }
    run_on_host_in(src, &[], &env)
}

/// [`run_on_host`], linked against a small C shim compiled from `c_src` —
/// what proves an `extern("c")` call crosses at the real machine convention
/// rather than merely a self-consistent one (§ the ABI handoff).
fn run_on_host_with_c_shim(src: &str, c_src: &str) -> std::process::Output {
    let shim = compile_c_shim(c_src);
    run_on_host_in_mode(src, &[], &[], false, None, &[shim], false)
}

/// Compile a C source file to an object with the host's `cc`, for
/// [`run_on_host_with_c_shim`].
fn compile_c_shim(c_src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("nestc-host-runs");
    std::fs::create_dir_all(&dir).unwrap();
    let stem = format!("cshim-{:x}.{}", hash(c_src), unique());
    let c_path = dir.join(format!("{stem}.c"));
    let o_path = dir.join(format!("{stem}.o"));
    std::fs::write(&c_path, c_src).unwrap();
    let cc = if cfg!(windows) { "clang" } else { "cc" };
    let status = std::process::Command::new(cc)
        .args(["-c", "-O0", "-o"])
        .arg(&o_path)
        .arg(&c_path)
        .status()
        .expect("the C compiler runs");
    assert!(status.success(), "cc failed to compile the shim");
    o_path
}

/// [`run_on_host_in`], saying whether this is a `--test` build, how much
/// stack the program is allowed, and any extra objects (a C shim) to link in.
fn run_on_host_in_mode(
    src: &str,
    settings: &[(&str, &str)],
    env: &[(&str, &str)],
    test: bool,
    stack: Option<u64>,
    extra_objects: &[PathBuf],
    no_std: bool,
) -> std::process::Output {
    let mut probe = LlvmBackend::default();
    let info = probe.target_info(None).expect("the host resolves");
    let mut session = Session::with_loader(Box::new(MemLoader::new().with("main", src)));
    session.options.target = info.target();
    session.options.test = test;
    // A program, built the way `nestc` builds one: with `std`'s runtime, or
    // with `--no-std` and none.
    session.options.std_runtime = !no_std;
    session.options.no_std = no_std;
    for (key, value) in settings {
        session.options.set(key, value).expect("a valid setting");
    }
    let file = session.load_entry("main").expect("entry loads");
    analyze(&mut session, file);
    assert!(!session.has_errors(), "{:#?}", session.diagnostics);
    let layouts = crate::ir::layout::Layouts::new(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        session.options.target,
    );
    let tests = if session.options.test {
        session.entry_package_tests()
    } else {
        Vec::new()
    };
    let program = crate::lir::lower::lower_against_libraries(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        &layouts,
        &session.options,
        &session.lang_items,
        &session.sources,
        &tests,
        &|_| false,
        &crate::lir::gc_desc::RootTables::default(),
    );

    let dir = std::env::temp_dir().join("nestc-host-runs");
    std::fs::create_dir_all(&dir).unwrap();
    let stem = format!("{:x}.{}", hash(src), unique());
    let object = dir.join(format!("{stem}.o"));
    let exe = dir.join(&stem);
    let mut backend = LlvmBackend::default();
    backend.target_info(None).expect("the host resolves");
    backend
        .emit_unit(program.unit(), OutputKind::Object, &object)
        .unwrap_or_else(|e| panic!("emitting:\n{e}"));
    let mut objects = vec![object];
    objects.extend(extra_objects.iter().cloned());
    // Without `std`, without its runtime: a program that still needed any of
    // it does not link.
    let mut link = crate::codegen::link::LinkOptions {
        std_runtime: !no_std,
        entry: crate::driver::own_entry(&session),
        ..Default::default()
    };
    // On Windows a stack's size is the executable's own, set when it is linked
    // (there is no `ulimit` to set it with when it starts; see `with_stack`).
    if let (true, Some(bytes)) = (cfg!(windows), stack) {
        link.args.push(format!("-Wl,/STACK:{bytes}"));
    }
    crate::codegen::link::link(&objects, &exe, &link).unwrap_or_else(|e| panic!("linking:\n{e}"));
    let mut command = match stack {
        Some(bytes) if !cfg!(windows) => with_stack(&exe, bytes),
        _ => std::process::Command::new(&exe),
    };
    command.envs(env.iter().copied());
    let mut out = command.output().expect("it runs");
    // `NEST_GC_STRESS=1 NEST_GC_VERIFY=1 cargo test` runs every program under
    // the collector's checks: the variables reach each program because it
    // inherits the environment. The verification report printed at exit is
    // then not the program's own output, and is taken out of what a test
    // reads — unless the test asked for it.
    if std::env::var_os("NEST_GC_VERIFY").is_some()
        && !env.iter().any(|(key, _)| *key == "NEST_GC_VERIFY")
    {
        out.stderr = without_verify_report(&out.stderr);
    }
    out
}

/// `stderr` without the line `NEST_GC_VERIFY` prints at exit.
fn without_verify_report(stderr: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(stderr);
    let kept: String = text
        .split_inclusive('\n')
        .filter(|l| !l.starts_with("nest: gc verify:"))
        .collect();
    kept.into_bytes()
}

/// A command that runs `exe` with its stack limited to `bytes`.
///
/// Through `sh`, whose `ulimit` is exactly this, rather than a `setrlimit` in a
/// `pre_exec` hook: macOS refuses `setrlimit(RLIMIT_STACK, ...)` with `EINVAL`
/// from inside the test binary — that was written first and is what this
/// comment is here for — while a freshly exec'd shell is allowed to set it.
///
/// `exec` is what keeps the answers honest. The shell is **replaced** by the
/// program, so the status the caller reads is the program's own, a signal and
/// an abort included, and not a shell's report of one. A limit the shell cannot
/// set exits `111` rather than running the program at whatever the machine's
/// limit happens to be, which is the failure this whole helper exists to stop.
fn with_stack(exe: &Path, bytes: u64) -> std::process::Command {
    let mut command = std::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(format!(
            "ulimit -s {} || exit 111; exec \"$0\"",
            bytes / 1024
        ))
        .arg(exe);
    command
}

// ===< The collector >===
//
// The programs are the ones in `src/testdata/gc`, where each says what it checks
// and what its exit status means.

/// Allocating far more than fits in memory, with a little of it kept, leaves the
/// collector's heap small.
#[test]
fn memory_nothing_reaches_is_collected() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let out = run_heavy_on_host_in(include_str!("../../testdata/gc/collects.nest"), &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the heap grew past 64 MB: {out:?}"
    );
}

/// No allocation escape analysis frees is still reachable, however it left its
/// scope. Freed memory is poisoned, so reading it is seen every time.
#[test]
fn nothing_is_freed_while_something_still_reaches_it() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let out = run_on_host_in(
        include_str!("../../testdata/gc/escapes.nest"),
        &[],
        &[("NEST_GC_POISON", "1")],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "the case numbered by the status read freed memory: {out:?}"
    );
}

/// What promotion put on the heap is traced from every pointer that reaches
/// it, so collections in between leave it intact (§6.6).
#[test]
fn a_promoted_value_survives_collection() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let out = run_on_host_in(
        include_str!("../../testdata/gc/promotes.nest"),
        &[],
        &[("NEST_GC_POISON", "1")],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "a promoted value was freed: {out:?}"
    );
}

/// The shadow stack and the static root tables hold up under the runtime's
/// verification mode (`NEST_GC_VERIFY`), which walks both at every allocation:
/// every root of every kind, through recursion, address-taken locals and
/// statics, and the collector's own test programs besides.
#[test]
fn the_shadow_stack_verifies_at_every_allocation() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    for (name, src) in [
        ("roots", include_str!("../../testdata/gc/roots.nest")),
        ("escapes", include_str!("../../testdata/gc/escapes.nest")),
        ("promotes", include_str!("../../testdata/gc/promotes.nest")),
    ] {
        let out = run_on_host_in(src, &[], &[("NEST_GC_VERIFY", "1")]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{name}: {out:?}");
        let report = err
            .lines()
            .find(|l| l.starts_with("nest: gc verify:"))
            .unwrap_or_else(|| panic!("{name}: no verification report: {err}"));
        let count = |what: &str| -> usize {
            report
                .split(", ")
                .find(|p| p.ends_with(what))
                .and_then(|p| p.split_whitespace().rev().nth(1))
                .and_then(|n| n.parse().ok())
                .unwrap_or(0)
        };
        assert!(
            count("frames") > 0,
            "{name}: no frames were walked: {report}"
        );
        assert!(count("roots") > 0, "{name}: no roots were seen: {report}");
        if name == "roots" {
            assert!(
                count("statics") > 0,
                "{name}: the static was not a root: {report}"
            );
        }
    }
}

/// `-C gc=none` keeps no books: no frame, no map, no head of the stack.
#[test]
fn gc_none_emits_no_shadow_stack() {
    use crate::common::options::GcMode;
    let src = "Node :: struct { next: *Node }\n\
               other :: func () { }\n\
               keep :: func (n: *Node) -> *Node {\n other()\n return n\n}\n";
    let precise = ir_gc(src, OptLevel::O0, true, None, GcMode::Precise);
    assert!(precise.contains("gc.frame"), "{precise}");
    assert!(precise.contains("@nest_gc_top"), "{precise}");
    let none = ir_gc(src, OptLevel::O0, true, None, GcMode::None);
    assert!(!none.contains("gc.frame"), "{none}");
    assert!(!none.contains("nest_gc_top"), "{none}");
}

/// A store of a reference through a pointer gets the write barrier; a store
/// of a non-reference, a store into a local, and the stores that fill an
/// object allocated since the last safepoint do not. `-C gc=none` emits none.
#[test]
fn heap_stores_of_references_get_a_write_barrier() {
    use crate::common::options::GcMode;
    let src = "{ new, copy_nonoverlapping } :: import <core/mem>\n\
               Node :: struct { next: *Node, n: i64 }\n\
               link :: func (a: *mut Node, b: *Node) { a.*.next = b }\n\
               count :: func (a: *mut Node, k: i64) { a.*.n = k }\n\
               fresh :: func (b: *Node) -> *Node {\n\
                   const a := new.<Node>()\n\
                   a.*.next = b\n\
                   a.*.n = 1\n\
                   return a\n\
               }\n\
               later :: func (b: *Node) -> *Node {\n\
                   const a := new.<Node>()\n\
                   count(a, 2)\n\
                   a.*.next = b\n\
                   return a\n\
               }\n\
               copy :: func (d: []mut *Node, s: []*Node) { copy_nonoverlapping(d, s) }\n\
               bytes :: func (d: []mut u8, s: []u8) { copy_nonoverlapping(d, s) }\n";
    let ir = ir_gc(src, OptLevel::O0, true, None, GcMode::Precise);
    let body = |name: &str| -> String {
        ir.lines()
            .skip_while(|l| !(l.starts_with("define") && l.contains(name)))
            .take_while(|l| *l != "}")
            .collect::<Vec<_>>()
            .join("\n")
    };
    let barriers = |name: &str| body(name).matches("call void @_NEbarrier").count();
    assert_eq!(barriers("link"), 1, "{}", body("link"));
    assert_eq!(barriers("count"), 0, "{}", body("count"));
    assert_eq!(barriers("fresh"), 0, "{}", body("fresh"));
    assert_eq!(barriers("later"), 1, "{}", body("later"));
    assert_eq!(barriers("copy"), 1, "{}", body("copy"));
    assert_eq!(barriers("bytes"), 0, "{}", body("bytes"));
    let none = ir_gc(src, OptLevel::O0, true, None, GcMode::None);
    assert!(!none.contains("_NEbarrier"), "{none}");
}

/// A leaked object outlives everything that reached it, until it is dropped,
/// and dropping some leaked objects keeps the rest.
#[test]
fn a_leaked_object_lives_until_it_is_dropped() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let out = run_heavy_on_host_in(include_str!("../../testdata/gc/leak.nest"), &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "a leaked node was collected: {out:?}"
    );
}

/// A pinned object outlives everything but its pins — a handle's, `gc_pin`'s,
/// `new_pinned`'s, `make_pinned`'s, `c.to_cstr`'s — with its address held only
/// by C, and verifies as a root.
#[test]
fn a_pinned_object_lives_while_only_c_holds_it() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let src = include_str!("../../testdata/gc/pin.nest");
    let out = run_heavy_on_host_in(src, &[]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "a pinned object was lost: {out:?}"
    );
    let out = run_heavy_on_host_in(src, &[("NEST_GC_VERIFY", "1")]);
    assert_eq!(out.status.code(), Some(0), "under NEST_GC_VERIFY: {out:?}");
}

/// Constants, types, traits, impls and functions declared inside a function
/// body are definitions like any other, and run as ones.
#[test]
fn local_items_run() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let out = run_on_host(include_str!("../../testdata/programs/local_items.nest"));
    assert_eq!(out.status.code(), Some(42), "{out:?}");
}

/// An `@using` field's lent fields read and write the sub-object they name.
#[test]
fn using_fields_run() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let out = run_on_host(include_str!("../../testdata/programs/using_fields.nest"));
    assert_eq!(out.status.code(), Some(42), "{out:?}");
}

/// **Recursion too deep to fit is a trap, not a segmentation fault.**
///
/// The stack has an end, and reaching it used to be a `SIGSEGV` from whichever
/// instruction happened to touch the guard page — no message, and nothing
/// naming the runaway function. Every function that can reach itself now checks
/// its own frame against the floor the runtime recorded at startup, so the
/// failure arrives the way the language's other failures do. A recursion that
/// *does* fit is untouched, which is the half worth guarding: a check that
/// fired early would make the language's own depth limit smaller than the
/// platform's.
///
/// **Both halves run with a stack this test chose**, not the machine's. A frame
/// of `f` is 96 bytes on both of this project's targets, so a hundred thousand
/// of them want about 9.6 MB: over a two-megabyte stack several times over, and
/// over the eight a developer's machine gives by default — but *under* what a
/// CI runner turned out to give, where the recursion simply returned and the
/// test failed with "it exited instead of trapping".
/// Whether a program ended in a trap rather than by exiting.
///
/// On Unix a trap is a signal, and a process killed by one has no exit code. On
/// Windows there are no signals: `abort` ends the process with code 3, or with
/// `STATUS_STACK_BUFFER_OVERRUN` when it fast-fails, and a fault with its
/// `NTSTATUS`, which is negative as an `i32`.
fn trapped(status: &std::process::ExitStatus) -> bool {
    match status.code() {
        None => true,
        Some(code) => cfg!(windows) && (code == 3 || code < 0),
    }
}

#[test]
fn recursion_past_the_end_of_the_stack_traps() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    /// Two megabytes: far under what the deep recursion below needs and far
    /// over what the shallow one does, so neither half is near the edge.
    const STACK: u64 = 2 * 1024 * 1024;

    let deep = run_on_host_with_stack(
        "f :: func (n: i32) -> i32 { if n == 0 { return 0 }; return f(n - 1) }\n\
         main :: func () -> i32 { return f(100000) }\n",
        STACK,
    );
    assert!(
        trapped(&deep.status),
        "it exited instead of trapping: {deep:?}"
    );
    let said = String::from_utf8_lossy(&deep.stderr);
    assert!(
        said.contains("stack overflow"),
        "it did not say what happened: {said}"
    );

    let shallow = run_on_host_with_stack(
        "f :: func (n: i32) -> i32 { if n == 0 { return 0 }; return f(n - 1) + 1 }\n\
         main :: func () -> i32 { return f(1000) - 990 }\n",
        STACK,
    );
    assert_eq!(
        shallow.status.code(),
        Some(10),
        "a recursion that fits ran wrong: {shallow:?}"
    );
}

/// **A test binary runs every test, and one failing test does not end the run.**
///
/// This is the whole of `@test` end to end: the attribute collected, the
/// functions kept, the table built, the runner called, a panic caught and the
/// next test started anyway. It is written as one program because that is the
/// only shape in which the last of those is a question — a suite whose second
/// test traps proves nothing about the third unless the third is there.
///
/// Both shapes a test may have are here (§5.6's neighbour rule, in
/// `ir::check::declarations`): one returning nothing and failing by trapping,
/// one returning a `Result` and failing by returning `.err`.
#[test]
fn a_test_binary_runs_every_test_and_survives_a_failure() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_tests_on_host(
        "add :: func (a: i32, b: i32) -> i32 { return a + b }\n\
         @test\n\
         adds :: func () { assert(add(2, 3) == 5) }\n\
         @test\n\
         divides :: func () { let z: i32 := 0; assert(add(1, 1) / z == 0) }\n\
         @test\n\
         ok_result :: func () -> Result.<void, str> { return .ok(()) }\n\
         @test\n\
         err_result :: func () -> Result.<void, str> { return .err(\"nope\") }\n\
         main :: func () -> i32 { return 7 }\n",
    );
    let said = String::from_utf8_lossy(&ran.stderr);
    // Every one of them reported, the two that failed included — which is the
    // point: a trap in the second would otherwise have ended the process.
    for name in ["adds", "divides", "ok_result", "err_result"] {
        assert!(said.contains(&format!("test {name} ...")), "{said}");
    }
    assert!(said.contains("2 passed; 2 failed"), "{said}");
    // The failures said what they were, through the ordinary panic report.
    assert!(said.contains("division by zero"), "{said}");
    assert!(
        said.contains("the test returned an error: \"nope\""),
        "{said}"
    );
    // A failing suite is a failing process.
    assert_eq!(ran.status.code(), Some(1), "{ran:?}");
}

/// **A failing `Result` test says what the error was, and where the test is.**
///
/// The message is `Debug`'s, so an enum arrives as the variant it holds and
/// text arrives quoted; the location is the `@test` function's own, passed into
/// `#lang("test_result")` rather than filled in by `#caller_location`, which
/// would have named the line inside `core` that raised the panic.
#[test]
fn a_failing_result_test_reports_its_error() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_tests_on_host(
        "E :: enum { NotFound(i32), Broken { why: str } }\n\
         @test\n\
         missing :: func () -> Result.<void, E> { return .err(.NotFound(7)) }\n\
         @test\n\
         broken :: func () -> Result.<void, E> { return .err(.Broken { why: \"no reason\" }) }\n\
         @test\n\
         text :: func () -> Result.<void, str> { return .err(\"nope\") }\n\
         main :: func () -> i32 { return 0 }\n",
    );
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(
        said.contains("the test returned an error: E.NotFound(7)"),
        "{said}"
    );
    assert!(
        said.contains("the test returned an error: E.Broken { why: \"no reason\" }"),
        "{said}"
    );
    assert!(
        said.contains("the test returned an error: \"nope\""),
        "{said}"
    );
    // The entry file, which is what the program was written in — not `core`.
    // `mem:` is the in-memory loader's prefix on a file's name.
    assert!(said.contains("\n  at mem:main:"), "{said}");
    assert!(!said.contains("test.nest"), "{said}");
    assert!(said.contains("0 passed; 3 failed"), "{said}");
    assert_eq!(ran.status.code(), Some(1), "{ran:?}");
}

/// A suite that passes exits `0`, and `main` is not what ran.
#[test]
fn a_passing_suite_exits_zero_and_does_not_run_main() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_tests_on_host(
        "@test\n\
         passes :: func () { assert(1 == 1) }\n\
         main :: func () -> i32 { return 42 }\n",
    );
    let said = String::from_utf8_lossy(&ran.stderr);
    assert!(said.contains("1 passed; 0 failed"), "{said}");
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
}

/// **An ordinary build is unchanged**: `main` runs, and a panic still stops the
/// program rather than returning into a guard nothing armed.
#[test]
fn a_test_function_changes_nothing_about_an_ordinary_build() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_on_host(
        "@test\n\
         never_runs :: func () { assert(false) }\n\
         main :: func () -> i32 { return 9 }\n",
    );
    assert_eq!(ran.status.code(), Some(9), "{ran:?}");
    assert!(String::from_utf8_lossy(&ran.stderr).is_empty());

    let failed = run_on_host("main :: func () -> i32 { assert(false); return 0 }\n");
    assert!(
        trapped(&failed.status),
        "it exited instead of trapping: {failed:?}"
    );
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("assertion failed"),
        "{failed:?}"
    );
}

/// **Optimizing changes nothing a program does**: at every `opt-level`, and for
/// the processor compiling, the same output, and an overflow that traps at `0`
/// still traps — the checked arithmetic is not something LLVM may fold away.
#[test]
fn every_opt_level_runs_the_same_program() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let src = "io :: import <std/io>\n\
               env :: import <std/os/env>\n\
               sum :: func (n: i32) -> i32 {\n\
               \x20 let mut t: i32 := 0\n\
               \x20 for i in 0..<n { t = t + i }\n\
               \x20 return t\n\
               }\n\
               main :: func () -> i32 {\n\
               \x20 io.println(f\"sum={sum(10)}\")\n\
               \x20 let big: i32 := 2147483600 + cast.<i32>(env.args().len()) * 100\n\
               \x20 io.println(f\"big={big}\")\n\
               \x20 return 0\n\
               }\n";
    for level in ["0", "1", "2", "3", "s", "z"] {
        let ran = run_on_host_with(src, &[("opt-level", level), ("target-cpu", "native")]);
        assert_eq!(
            String::from_utf8_lossy(&ran.stdout),
            "sum=45\n",
            "at opt-level={level}"
        );
        assert!(
            !ran.status.success(),
            "the overflow trapped at opt-level={level}"
        );
    }
}

/// The types `std/serialize`'s tests write and read: every shape the blanket
/// impl walks by reflection, and every concrete impl beside it.
const SERIALIZE_TYPES: &str = r##"
io :: import <std/io>
string :: import <std/text/string>
{ String } :: import <std/text/string>
col :: import <std/collections>
{ Vec } :: import <std/collections>
{ rename, skip } :: import <std/serialize>
json :: import <std/serialize/json>
toml :: import <std/serialize/toml>

Id :: distinct usize
Server :: struct { host: str, port: u16, ratio: f64 }
Dep :: struct { name: String, optional: bool }
Config :: struct {
  title: String,
  @rename(name: "max-count") max: i64,
  @skip cache: i32,
  tags: Vec.<str>,
  server: Server,
  deps: Vec.<Dep>,
  maybe: Option.<i32>,
  nothing: Option.<i32>,
  pair: (i32, bool),
  id: Id,
  letter: char,
}

sample :: func () -> Config {
  let mut tags: Vec.<str> := col.vec.new.<str>()
  tags.push("a")
  tags.push("b \"c\"\n")
  let mut deps: Vec.<Dep> := col.vec.new.<Dep>()
  deps.push(Dep { name: string.from("core"), optional: false })
  deps.push(Dep { name: string.from("é☃"), optional: true })
  return Config {
    title: string.from("t"), max: -3, cache: 9, tags: tags,
    server: Server { host: "localhost", port: 8080, ratio: 0.1 },
    deps: deps, maybe: .some(4), nothing: .none, pair: (1, true),
    id: cast.<Id>(42), letter: 'λ',
  }
}
"##;

/// **A struct round-trips through JSON**, a renamed member is written under its
/// attribute's key and a skipped one not at all, and a malformed document is an
/// error that says where — not a trap.
#[test]
fn a_struct_round_trips_through_json() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let src = format!(
        "{SERIALIZE_TYPES}{}",
        r##"
main :: func () -> i32 {
  let c: Config := sample()
  let s: String := json.to_string(c).match { .ok(s) => s, .err(e) => { io.println(f"{e}"); return 1 } }
  io.println(s.as_str())
  let back: Config := json.from_str.<Config>(s.as_str()).match { .ok(v) => v, .err(e) => { io.println(f"{e}"); return 2 } }
  if back.cache != 0 { return 3 }
  if json.to_string(back).!.as_str() != s.as_str() { return 4 }
  io.println(json.to_string_pretty(back.server).!.as_str())

  // Unknown keys are skipped, escapes and surrogate pairs decode, an integer
  // reads as a float, and a missing `Option` is `.none`.
  let loose: str := "{\"extra\": {\"a\": [1, 2.5e3, null, true, \"x\"]}, \"title\": \"\\u00e9\\ud83d\\ude00\", \"max-count\": 1, \"tags\": [], \"server\": {\"host\": \"h\", \"port\": 1, \"ratio\": 2}, \"deps\": [], \"pair\": [0, false], \"id\": 7, \"letter\": \"x\"}"
  let l: Config := json.from_str.<Config>(loose).match { .ok(v) => v, .err(e) => { io.println(f"{e}"); return 5 } }
  io.println(json.to_string(l).!.as_str())

  let bad: []str := .{
    "{\"title\": \"t\",\n  \"tags\": [\"a\",]}",
    "{\"title\": \"t\"}",
    "{\"title\": 5}",
    "[1, 2",
  }
  for b in bad {
    json.from_str.<Config>(b).match { .ok(_) => { return 6 }, .err(e) => io.println(f"{e}") }
  }
  json.from_str.<Vec.<i32>>("[1, 2] x").match { .ok(_) => { return 8 }, .err(e) => io.println(f"{e}") }
  json.from_str.<Vec.<i32>>("[1, 2").match { .ok(_) => { return 9 }, .err(e) => io.println(f"{e}") }
  json.from_str.<Server>("{\"host\": \"h\", \"port\": 65536, \"ratio\": 1}").match {
    .ok(_) => { return 7 },
    .err(e) => io.println(f"{e}"),
  }
  return 0
}
"##
    );
    let ran = run_on_host(&src);
    let stdout = String::from_utf8_lossy(&ran.stdout);
    assert_eq!(
        ran.status.code(),
        Some(0),
        "exited {}, stdout:\n{stdout}",
        ran.status
    );
    assert_eq!(
        stdout,
        "{\"title\":\"t\",\"max-count\":-3,\"tags\":[\"a\",\"b \\\"c\\\"\\n\"],\"server\":{\"host\":\"localhost\",\"port\":8080,\"ratio\":0.1},\"deps\":[{\"name\":\"core\",\"optional\":false},{\"name\":\"é☃\",\"optional\":true}],\"maybe\":4,\"nothing\":null,\"pair\":[1,true],\"id\":42,\"letter\":\"λ\"}\n\
         {\n  \"host\": \"localhost\",\n  \"port\": 8080,\n  \"ratio\": 0.1\n}\n\
         {\"title\":\"é😀\",\"max-count\":1,\"tags\":[],\"server\":{\"host\":\"h\",\"port\":1,\"ratio\":2.0},\"deps\":[],\"maybe\":null,\"nothing\":null,\"pair\":[0,false],\"id\":7,\"letter\":\"x\"}\n\
         2:16: a trailing `,` in an array\n\
         1:15: missing key `max-count`\n\
         1:11: expected a string, found `5`\n\
         1:1: expected `{`, found `[`\n\
         1:8: expected the end of the document, found `x`\n\
         1:6: expected `,` or `]`, found the end of the document\n\
         1:28: 65536 does not fit in a `u16`\n"
    );
}

/// **A struct round-trips through TOML**: plain keys first, then `[tables]`,
/// then `[[arrays of tables]]`; a `.none` is left out and reads back as one;
/// and an error in the text says where in it, one in the values says which key.
#[test]
fn a_struct_round_trips_through_toml() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let src = format!(
        "{SERIALIZE_TYPES}{}",
        r##"
main :: func () -> i32 {
  let c: Config := sample()
  let s: String := toml.to_string(c).match { .ok(s) => s, .err(e) => { io.println(f"{e}"); return 1 } }
  io.print(s.as_str())
  let back: Config := toml.from_str.<Config>(s.as_str()).match { .ok(v) => v, .err(e) => { io.println(f"{e}"); return 2 } }
  if back.cache != 0 { return 3 }
  if toml.to_string(back).!.as_str() != s.as_str() { return 4 }

  let doc: str := "# comment\ntitle = 'lit'\nmax-count = 0xf_f\ntags = [\n  \"x\", # here\n  \"y\",\n]\npair = [2, false]\nid = 1_000\nletter = \"\\u03BB\"\n\n[server]\nhost = \"h\"\nport = 1\nratio = 3\nextra.dotted = inf\n\n[[deps]]\nname = \"a\"\noptional = false\n"
  let d: Config := toml.from_str.<Config>(doc).match { .ok(v) => v, .err(e) => { io.println(f"{e}"); return 5 } }
  io.println("---")
  io.print(toml.to_string(d).!.as_str())
  io.println("---")

  let bad: []str := .{
    "title = \"x\"\ntitle = \"y\"\n",
    "[a]\nb = 1\n[a]\n",
    "n = 0x_ff\n",
    "s = \"open\n",
    "d = 1979-05-27\n",
    "title = \"x\"\nmax-count = 1\ntags = []\npair = [1, true]\nid = 1\nletter = \"l\"\n[server]\nhost = \"h\"\nport = 70000\nratio = 1.0\n",
    "title = \"x\"\nmax-count = 1\ntags = []\npair = [1, true]\nid = 1\nletter = \"l\"\n[server]\nhost = \"h\"\nport = 7\nratio = 1.0\n[[deps]]\nname = 3\n",
  }
  for b in bad {
    toml.from_str.<Config>(b).match { .ok(_) => { return 6 }, .err(e) => io.println(f"{e}") }
  }
  toml.to_string(c.tags).match { .ok(_) => { return 7 }, .err(e) => io.println(f"{e}") }
  return 0
}
"##
    );
    let ran = run_on_host(&src);
    let stdout = String::from_utf8_lossy(&ran.stdout);
    assert_eq!(
        ran.status.code(),
        Some(0),
        "exited {}, stdout:\n{stdout}",
        ran.status
    );
    assert_eq!(
        stdout,
        "title = \"t\"\n\
         max-count = -3\n\
         tags = [\"a\", \"b \\\"c\\\"\\n\"]\n\
         maybe = 4\n\
         pair = [1, true]\n\
         id = 42\n\
         letter = \"λ\"\n\
         \n\
         [server]\n\
         host = \"localhost\"\n\
         port = 8080\n\
         ratio = 0.1\n\
         \n\
         [[deps]]\n\
         name = \"core\"\n\
         optional = false\n\
         \n\
         [[deps]]\n\
         name = \"é☃\"\n\
         optional = true\n\
         ---\n\
         title = \"lit\"\n\
         max-count = 255\n\
         tags = [\"x\", \"y\"]\n\
         pair = [2, false]\n\
         id = 1000\n\
         letter = \"λ\"\n\
         \n\
         [server]\n\
         host = \"h\"\n\
         port = 1\n\
         ratio = 3.0\n\
         \n\
         [[deps]]\n\
         name = \"a\"\n\
         optional = false\n\
         ---\n\
         2:9: the key `title` is defined twice\n\
         3:4: the table `a` is defined twice\n\
         1:7: expected a digit, found `_`\n\
         1:10: a string with no closing `\"`\n\
         1:9: dates, times and other values are not supported\n\
         server.port: 70000 does not fit in a `u16`\n\
         deps[0].name: expected a string, found an integer\n\
         a TOML document is a table, and this is an array\n"
    );
}

/// A function **nothing outside its own codegen unit names** is emitted with
/// internal linkage (§11). That is what the language gets in place of a
/// calling convention of its own: LLVM promotes an internal function whose
/// every use is a direct call to `fastcc` and rewrites the sites in the same
/// step, which is the part a front end must not do by hand.
///
/// In an executable that is every Nest function but the ones C can reach: an
/// `@public` function has no caller outside the program, and a method a
/// **vtable** carries is referred to only from the units that carry the
/// vtable. An instantiation is internal too, where only its own unit calls it.
#[test]
fn a_function_only_its_own_unit_calls_is_internal() {
    let text = ir("helper :: func (a: i32) -> i32 { return a + 1 }\n\
         @public exported :: func (a: i32) -> i32 { return a + 2 }\n\
         id :: func <T> (x: T) -> T { return x }\n\
         Weigh :: trait { weight :: func (self: *Self) -> i32 }\n\
         Thing :: struct { hp: i32 }\n\
         impl Weigh for Thing { weight :: func (self: *Thing) -> i32 { return self.hp } }\n\
         @public go :: func (t: *Thing) -> i32 {\n\
             const seen: *dyn Weigh := t\n\
             return helper(1) + exported(2) + seen.weight() + id(3)\n\
         }\n\
         @public callback :: extern(\"c\") func (a: i32) -> i32 { return a }\n");
    assert!(
        text.contains("define internal i32 @_NC6helper"),
        "a private function only its own unit calls is not internal:\n{text}"
    );
    assert!(
        text.contains("define internal i32 @_NC8exported"),
        "an `@public` function of an executable is not internal:\n{text}"
    );
    assert!(
        text.contains("define internal i32 @_NC5ThingXN5WeighIE6weight"),
        "a method only its own unit's vtable carries is not internal:\n{text}"
    );
    assert!(
        !text.contains("weak_odr"),
        "an instantiation only its own unit calls is not internal:\n{text}"
    );
    assert!(
        text.contains("define i32 @callback"),
        "a function C can reach is not external:\n{text}"
    );
}

/// …and **not** when the compilation is a library (§11).
///
/// A library does not know its callers: the packages compiled against it are
/// not in this build, and `@public` does not name everything they can reach —
/// a trait impl's method carries no visibility of its own. An internal function
/// nothing in *this* compilation calls is deleted by the backend, so
/// internalizing one here is a link error in somebody else's build, which is
/// how this was found: `core`'s `impl Eq for TypeId` went missing from
/// `core.nlib` and `std` could not link against it.
#[test]
fn a_library_internalizes_nothing() {
    let src = "helper :: func (a: i32) -> i32 { return a + 1 }\n\
               @public go :: func (a: i32) -> i32 { return helper(a) }\n";
    assert!(
        ir(src).contains("define internal i32 @_NC6helper"),
        "the whole-program build stopped internalizing"
    );
    let text = library_ir(src);
    assert!(
        !text.contains("internal i32 @_NC6helper"),
        "a library internalized a definition its callers are not here to name:\n{text}"
    );
    assert!(
        text.contains("define i32 @_NC6helper"),
        "the definition is not external in a library build:\n{text}"
    );
}

/// The other half of the same fact, at `-C opt-level=2`: LLVM takes an internal
/// function whose every use is a direct call and gives it its **own** fast
/// convention, definition and call site together. Nothing in this compiler asks
/// for `fastcc` — the linkage is the whole of what it says (§11).
#[test]
fn llvm_gives_an_internal_function_the_fast_convention() {
    let text = ir_at(
        "helper :: #inline(never) func (a: i32) -> i32 { return a * a + 1 }\n\
         @public go :: extern(\"c\") func (a: i32) -> i32 { return helper(a) + helper(a + 1) }\n",
        OptLevel::O2,
    );
    assert!(
        text.contains("fastcc i32 @_NC6helper"),
        "LLVM did not promote the internal function:\n{text}"
    );
    assert!(
        text.contains("call fastcc i32 @_NC6helper"),
        "the call site was left at the C convention:\n{text}"
    );
}

/// `#callconv("...")` reaches LLVM on the function **and** on every call to it
/// (§9). Both halves matter: LLVM keeps the convention per call site, so a site
/// left at the default would pass its arguments one way and the callee would
/// read them another — a miscompile nothing before run time reports.
#[test]
fn a_calling_convention_is_set_on_the_function_and_on_its_calls() {
    let text = ir(
        "helper :: #callconv(\"stdcall\") func (a: i32) -> i32 { return a + 1 }\n\
         @public go :: func () -> i32 { return helper(1) }\n",
    );
    // 64 is `llvm::CallingConv::X86_StdCall`.
    assert!(
        text.contains("define internal x86_stdcallcc i32"),
        "the definition is not stdcall:\n{text}"
    );
    assert!(
        text.contains("call x86_stdcallcc i32"),
        "the call site is not stdcall:\n{text}"
    );
    // And a function with no directive is left alone: C is the default, and
    // LLVM prints nothing for it.
    let plain = ir("@public go :: func (a: i32) -> i32 { return a + 1 }\n");
    assert!(!plain.contains("stdcallcc"), "{plain}");
}

/// A `#repr("C")` enum reaches the backend with C's own discriminant type: the
/// tag member is an `i32`, where the same enum without the directive would have
/// the one byte its two discriminants fit in (§9, §11).
#[test]
fn a_repr_c_enums_tag_is_a_c_int() {
    let src = "E :: #repr(\"C\") enum { ok = 0, io = 5 }\n\
               @public pick :: func (e: E) -> i32 { return e.match { .ok => 1, .io => 2 } }\n";
    let text = ir(src);
    assert!(
        text.contains("%E = type { i32, [0 x i8] }"),
        "the tag is not an i32:\n{text}"
    );
    // And the switch that reads it compares against the discriminants the
    // program wrote, not against positions.
    assert!(text.contains("i32 5, label"), "no arm for `io`:\n{text}");
    let plain = ir(&src.replace("#repr(\"C\") ", ""));
    assert!(
        plain.contains("%E = type { i8, [0 x i8] }"),
        "without the directive the tag should be one byte:\n{plain}"
    );
}

// ===< Format specifiers >===
//
// What `{x:?}`, `{x:>8}` and the rest of §6.11's specifiers come out as, run
// rather than read: a specifier is spent while desugaring, so the only place its
// effect exists is the bytes the program writes.

/// `{x:?}` calls `Debug` where `{x}` calls `Display`, and the two differ on
/// exactly the values they are meant to: text is quoted and a struct is spelled
/// out.
#[test]
fn a_question_mark_specifier_is_the_debug_trait() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_on_host(
        r#"
io :: import <std/io>

Point :: struct { x: i32, label: str }

main :: func () -> i32 {
    let p: Point := Point { x: 1, label: "hi" }
    io.println(f"{p:?}")
    io.println(f"{"hi"} {"hi":?}")
    return 0
}
"#,
    );
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "Point { x: 1, label: \"hi\" }\nhi \"hi\"\n",
        "{ran:?}"
    );
}

/// A width pads the value out to it, at whichever end the alignment names, with
/// whatever the fill is — and a value already that wide is left alone.
#[test]
fn a_width_pads_the_value_to_it() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_on_host(
        r#"
io :: import <std/io>

main :: func () -> i32 {
    io.println(f"[{42:6}]")
    io.println(f"[{42:<6}]")
    io.println(f"[{42:>6}]")
    io.println(f"[{7:^5}]")
    io.println(f"[{"ab":*^6}]")
    io.println(f"[{123456:3}]")
    return 0
}
"#,
    );
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "[42    ]\n[42    ]\n[    42]\n[  7  ]\n[**ab**]\n[123456]\n",
        "{ran:?}"
    );
}

/// `0` pads with zeroes **after** the sign, and `+` writes a sign onto a value
/// that has none of its own — the one after the other, so `{n:+06}` is a signed
/// number in a zero-filled field rather than zeroes in front of a sign.
#[test]
fn the_zero_and_plus_flags_write_around_the_sign() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_on_host(
        r#"
io :: import <std/io>

main :: func () -> i32 {
    io.println(f"[{-42:06}]")
    io.println(f"[{42:06}]")
    io.println(f"[{42:+}]")
    io.println(f"[{-42:+}]")
    io.println(f"[{42:+06}]")
    return 0
}
"#,
    );
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "[-00042]\n[000042]\n[+42]\n[-42]\n[+00042]\n",
        "{ran:?}"
    );
}

/// A width counts **characters**, not bytes: padding a value whose text is not
/// ASCII fills it to the width a reader sees.
#[test]
fn a_width_counts_characters_and_not_bytes() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_on_host(
        r#"
io :: import <std/io>

main :: func () -> i32 {
    io.println(f"[{"äö":>4}]")
    io.println(f"[{"äö":ä<4}]")
    return 0
}
"#,
    );
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "[  äö]\n[äöää]\n",
        "{ran:?}"
    );
}

/// A radix specifier calls the trait for that base, and `#` writes the prefix
/// that names it — inside the field, so a width counts it and zero-padding
/// lands after it.
#[test]
fn a_radix_specifier_writes_the_value_in_that_base() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_on_host(
        r#"
io :: import <std/io>

main :: func () -> i32 {
    io.println(f"{255:x} {255:X} {255:b} {255:o}")
    io.println(f"{255:#x} {255:#X} {255:#b} {255:#o}")
    io.println(f"[{255:#08x}]")
    io.println(f"[{255:>8x}]")
    io.println(f"{0:x} {0:b}")
    // `usize` is `distinct`, and inherits the methods the family has.
    let n: usize := 48879
    io.println(f"{n:x}")
    return 0
}
"#,
    );
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "ff FF 11111111 377\n0xff 0xFF 0b11111111 0o377\n[0x0000ff]\n[      ff]\n0 0\nbeef\n",
        "{ran:?}"
    );
}

/// A radix writes the **bits**, so a negative number comes out as the two's
/// complement it is rather than as a sign and a magnitude.
#[test]
fn a_radix_writes_a_signed_value_as_its_bits() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_on_host(
        r#"
io :: import <std/io>

main :: func () -> i32 {
    let n: i32 := -1
    let b: i8 := -2
    io.println(f"{n:x} {b:b}")
    return 0
}
"#,
    );
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "ffffffff 11111110\n",
        "{ran:?}"
    );
}

/// A float writes the **shortest** text that reads back as the same bits, which
/// is what makes `0.1` come out as it was written rather than as the seventeen
/// digits the double actually holds.
#[test]
fn a_float_writes_the_shortest_text_that_round_trips() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_on_host(
        r#"
io :: import <std/io>

main :: func () -> i32 {
    let a: f64 := 1.5
    let b: f64 := 1.0
    let c: f64 := 0.1
    let d: f64 := 1.0 / 3.0
    io.println(f"{a} {b} {c} {d}")
    // A literal with nothing constraining it is an `f64` (§3.1).
    io.println(f"{0.0} {-2.25} {100.0}")
    let e: f32 := 0.1
    io.println(f"{e} {e:?}")
    // One `impl <T: Float> Display for T` covers all three widths, and each
    // rounds to its own: `0.1` is a different number in every one of them.
    let h: f16 := 0.1
    let big: f16 := 2048.0
    io.println(f"{h} {big}")
    return 0
}
"#,
    );
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "1.5 1 0.1 0.3333333333333333\n0 -2.25 100\n0.1 0.1\n0.1 2048\n",
        "{ran:?}"
    );
}

/// The magnitudes at either end: written out where the digits are worth reading
/// and in exponent form where the positional text would be almost all zeroes,
/// and the three values that are not numbers.
#[test]
fn a_float_far_from_one_is_written_with_an_exponent() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_on_host(
        r#"
io :: import <std/io>

main :: func () -> i32 {
    let small: f64 := 0.00001
    let smaller: f64 := 0.0000001
    let big: f64 := 100000000000000000.0
    io.println(f"{small} {smaller} {big}")
    let zero: f64 := 0.0
    let nan: f64 := zero / zero
    let inf: f64 := 1.0 / zero
    io.println(f"{nan} {inf} {0.0 - inf}")
    return 0
}
"#,
    );
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "0.00001 1e-7 1e17\nNaN inf -inf\n",
        "{ran:?}"
    );
}

/// A program built with `--no-std` brings its own global allocator — a bump
/// pointer over a static buffer — and `new`, `make` and a promoted address all
/// allocate from it (`testdata/no_std/bump.nest`).
#[test]
fn a_no_std_program_allocates_from_its_own_allocator() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_no_std_on_host(include_str!("../../testdata/no_std/bump.nest"));
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
}

/// A program that claims `#lang("start")` itself is started there: no entry
/// is generated, and its claim is the process's entry point — what a program
/// for bare metal writes. Run on macOS, where the kernel still loads
/// `libSystem`, and on Windows, where the image's entry is called by the
/// loader: on both a returned status is the exit status.
#[test]
#[cfg(any(target_os = "macos", windows))]
fn a_program_s_own_start_is_where_it_starts() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_no_std_on_host(
        "{ Location } :: import <core/loc>\n\
         { trap } :: import <core/fail>\n\
         halt :: #lang(\"panic_handler\") func (msg: str, loc: Location) -> never { trap() }\n\
         boot :: #lang(\"start\") extern(\"c\") func () -> i32 { return 7 }\n",
    );
    assert_eq!(ran.status.code(), Some(7), "{ran:?}");
}

/// **A program built with `--no-std` needs nothing from a C library.** Every
/// function its object declares rather than defines is one of the builtins'
/// (`runtime/nest_builtins.c`), the four byte operations a C compiler also
/// lowers to calls (`runtime/nest_mem.c` supplies them without one), or LLVM's
/// own — so it links without the runtime, the collector and libc.
#[test]
fn a_no_std_program_needs_nothing_from_a_c_library() {
    let src = include_str!("../../testdata/no_std/bump.nest");
    let mut session = Session::with_loader(Box::new(MemLoader::new().with("main", src)));
    session.options.no_std = true;
    let file = session.load_entry("main").expect("entry loads");
    analyze(&mut session, file);
    assert!(!session.has_errors(), "{:#?}", session.diagnostics);
    let layouts = crate::ir::layout::Layouts::new(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        session.options.target,
    );
    let program = crate::lir::lower(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        &layouts,
        &session.options,
        &session.lang_items,
        &session.sources,
    );
    let mut backend = LlvmBackend::default();
    backend.target_info(None).expect("the host resolves");
    backend.configure(&session.options);
    let dir = std::env::temp_dir().join("nestc-llvm-tests");
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join(format!("{:x}.{}.ll", hash(src), unique()));
    backend
        .emit_unit(program.unit(), OutputKind::Ir, &out)
        .unwrap_or_else(|e| panic!("emitting:\n{e}"));
    let text = std::fs::read_to_string(&out).unwrap();
    let declared: Vec<&str> = text
        .lines()
        .filter(|l| l.starts_with("declare"))
        .filter_map(|l| l.split('@').nth(1)?.split('(').next())
        .collect();
    let allowed = |s: &str| {
        s.starts_with("llvm.")
            || s.starts_with("nest_f128_")
            || matches!(s, "memcpy" | "memset" | "memmove" | "memcmp")
    };
    let foreign: Vec<&&str> = declared.iter().filter(|s| !allowed(s)).collect();
    assert!(foreign.is_empty(), "declared from outside: {foreign:?}");
}

/// The digits are exact at the edges: the least subnormal and the greatest
/// finite value of each width, a precision that ties and rounds half to even,
/// and a fixed form hundreds of digits long.
#[test]
fn a_float_s_digits_are_exact_at_the_edges() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_on_host(
        r#"
io :: import <std/io>
{ transmute } :: import <core/mem>

main :: func () -> i32 {
    let one: u64 := 1
    let top: u64 := 9218868437227405311
    let tiny: f64 := transmute.<f64>(one)
    let max: f64 := transmute.<f64>(top)
    io.println(f"{tiny} {max} {0.0 - tiny}")
    let one32: u32 := 1
    let top32: u32 := 2139095039
    let one16: u16 := 1
    let tiny32: f32 := transmute.<f32>(one32)
    let max32: f32 := transmute.<f32>(top32)
    let tiny16: f16 := transmute.<f16>(one16)
    io.println(f"{tiny32} {max32} {tiny16}")
    let eighth: f64 := 0.125
    let three: f64 := 0.375
    let nines: f64 := 9.995
    io.println(f"{eighth:.2} {three:.2} {nines:.2} {0.0009:.2} {0.009:.2}")
    let huge: f64 := 10000000000000000000000.0
    io.println(f"{huge:.1} {123456.0} {0.3} {2.0 / 3.0}")
    let sign: u64 := 9223372036854775808
    let neg: f64 := transmute.<f64>(sign)
    io.println(f"{neg} {neg:.1}")
    return 0
}
"#,
    );
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "5e-324 1.7976931348623157e308 -5e-324\n\
         1e-45 3.4028235e38 6e-8\n\
         0.12 0.38 9.99 0.00 0.01\n\
         10000000000000000000000.0 123456 0.3 0.6666666666666666\n\
         -0 -0.0\n",
        "{ran:?}"
    );
}

/// A precision is digits after the point on a number and a maximum length on a
/// text — and it counts characters there, as a width does.
#[test]
fn a_precision_writes_digits_or_shortens_a_text() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_on_host(
        r#"
io :: import <std/io>

main :: func () -> i32 {
    let pi: f64 := 3.14159
    let one: f64 := 1.0
    io.println(f"{pi:.2} {one:.3} {pi:.0}")
    let third: f32 := 1.0 / 3.0
    io.println(f"{third:.4}")
    io.println(f"[{"hello":.3}] [{"hi":.5}] [{"äöü":.2}]")
    // A precision and a width are answered by different halves of the
    // desugaring, so both at once is both.
    io.println(f"[{pi:>8.2}] [{pi:08.2}] [{pi:+.1}]")
    return 0
}
"#,
    );
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "3.14 1.000 3\n0.3333\n[hel] [hi] [äö]\n[    3.14] [00003.14] [+3.1]\n",
        "{ran:?}"
    );
}

/// A trait's **default body** reads the associated items of whichever impl was
/// selected, not the trait's own declarations.
///
/// The declarations are placeholders: an associated constant the trait declares
/// holds no value, and an associated type it declares names nothing. A body
/// written in those terms has to arrive at the impl's answers, and until it did
/// this compiled and then read whatever was at that symbol — a wrong number
/// rather than an error, which is the worst way to be wrong.
#[test]
fn a_default_body_reads_the_impl_s_associated_items() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    let ran = run_on_host(
        r#"
io :: import <std/io>
{ size_of } :: import <core/mem>

Width :: trait {
    // One of each kind, because they travel by different routes: a type is
    // substituted as a type, a constant is a global that has to be remapped.
    Bits :: type
    BITS: u16

    // Neither name is known here; both are answered by the impl below.
    bytes :: func (self: Self) -> usize { return size_of.<Self.Bits>() }
    bits :: func (self: Self) -> u16 { return Self.BITS }
}

impl Width for f32 { Bits :: u32  BITS :: 32 }
impl Width for f64 { Bits :: u64  BITS :: 64 }

main :: func () -> i32 {
    let a: f64 := 1.0
    let b: f32 := 1.0
    io.println(f"{a.bytes()} {a.bits()} {b.bytes()} {b.bits()}")
    return 0
}
"#,
    );
    assert_eq!(
        String::from_utf8_lossy(&ran.stdout),
        "8 64 4 32\n",
        "{ran:?}"
    );
}

// ===< The C ABI >===
//
// Reading the emitted IR proves nothing here — a coercion this backend gets
// wrong and a real C caller gets wrong the same way would still agree with
// each other. These link against a small C shim built with the host's own
// `cc` and run, which is the only thing that proves the machine convention
// (§ the ABI handoff): a 4-byte and a 16-byte aggregate, each coerced into
// registers; a 24-byte one, passed and returned indirectly; and a small
// aggregate returned by value, the other direction the same coercion runs.
const C_ABI_SHIM: &str = r#"
#include <stdint.h>

typedef struct { uint8_t r, g, b, a; } Color4;
typedef struct { int64_t a, b; } Pair16;
typedef struct { int64_t a, b, c; } Big24;

int32_t sum_color4(Color4 c) { return (int32_t)c.r + c.g + c.b + c.a; }
Color4 make_color4(uint8_t r, uint8_t g, uint8_t b, uint8_t a) {
    Color4 c = { r, g, b, a };
    return c;
}
int64_t sum_pair16(Pair16 p) { return p.a + p.b; }
int64_t sum_big24(Big24 x) { return x.a + x.b + x.c; }
Big24 make_big24(void) {
    Big24 b = { 10, 20, 30 };
    return b;
}

// Past the integer register file: an aggregate that needs two registers when
// only one is left goes on the stack *whole*, never half in the last register.
int64_t pair16_after7(int64_t a, int64_t b, int64_t c, int64_t d, int64_t e,
                      int64_t f, int64_t g, Pair16 p) {
    return a + b + c + d + e + f + g + p.a + p.b;
}

// Two small aggregates past the register file, where the size of the stack
// slot each one takes is the whole question.
int32_t color4_pair_after8(int64_t a, int64_t b, int64_t c, int64_t d,
                           int64_t e, int64_t f, int64_t g, int64_t h,
                           Color4 x, Color4 y) {
    return (int32_t)x.r * 1000 + y.r;
}

// An indirectly passed argument is the callee's own copy: a write through it
// must not reach the caller's value.
int64_t bump_big24(Big24 x) {
    x.a += 100;
    return x.a;
}
"#;

#[test]
fn an_extern_c_aggregate_crosses_at_the_real_machine_convention() {
    let ran = run_on_host_with_c_shim(
        r#"
Color4 :: #repr("c") struct { r: u8, g: u8, b: u8, a: u8 }
Pair16 :: #repr("c") struct { a: i64, b: i64 }
Big24 :: #repr("c") struct { a: i64, b: i64, c: i64 }

sum_color4 :: extern("c") func (c: Color4) -> i32
make_color4 :: extern("c") func (r: u8, g: u8, b: u8, a: u8) -> Color4
sum_pair16 :: extern("c") func (p: Pair16) -> i64
sum_big24 :: extern("c") func (x: Big24) -> i64
make_big24 :: extern("c") func () -> Big24

@public main :: func () -> i32 {
    const c := Color4 { r: 1, g: 2, b: 3, a: 4 }
    if sum_color4(c) != 10 { return 1 }
    const mc := make_color4(5, 6, 7, 8)
    if mc.r != 5 { return 2 }
    if mc.g != 6 { return 3 }
    if mc.b != 7 { return 4 }
    if mc.a != 8 { return 5 }
    const p := Pair16 { a: 100, b: 23 }
    if sum_pair16(p) != 123 { return 6 }
    const big := Big24 { a: 1, b: 2, c: 3 }
    if sum_big24(big) != 6 { return 7 }
    const mb := make_big24()
    if mb.a != 10 { return 8 }
    if mb.b != 20 { return 9 }
    if mb.c != 30 { return 10 }
    return 0
}
"#,
        C_ABI_SHIM,
    );
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
}

#[test]
fn an_extern_c_aggregate_past_the_register_file_goes_on_the_stack_whole() {
    let ran = run_on_host_with_c_shim(
        r#"
Pair16 :: #repr("c") struct { a: i64, b: i64 }

pair16_after7 :: extern("c") func (
    a: i64, b: i64, c: i64, d: i64, e: i64, f: i64, g: i64, p: Pair16,
) -> i64

@public main :: func () -> i32 {
    const p := Pair16 { a: 700, b: 20 }
    if pair16_after7(1, 2, 3, 4, 5, 6, 7, p) != 748 { return 1 }
    return 0
}
"#,
        C_ABI_SHIM,
    );
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
}

#[test]
fn an_extern_c_aggregate_on_the_stack_takes_the_slot_the_abi_says() {
    let ran = run_on_host_with_c_shim(
        r#"
Color4 :: #repr("c") struct { r: u8, g: u8, b: u8, a: u8 }

color4_pair_after8 :: extern("c") func (
    a: i64, b: i64, c: i64, d: i64, e: i64, f: i64, g: i64, h: i64,
    x: Color4, y: Color4,
) -> i32

@public main :: func () -> i32 {
    const x := Color4 { r: 11, g: 0, b: 0, a: 0 }
    const y := Color4 { r: 22, g: 0, b: 0, a: 0 }
    if color4_pair_after8(1, 2, 3, 4, 5, 6, 7, 8, x, y) != 11022 { return 1 }
    return 0
}
"#,
        C_ABI_SHIM,
    );
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
}

#[test]
fn an_indirect_extern_c_argument_is_the_callees_own_copy() {
    let ran = run_on_host_with_c_shim(
        r#"
Big24 :: #repr("c") struct { a: i64, b: i64, c: i64 }

bump_big24 :: extern("c") func (x: Big24) -> i64

@public main :: func () -> i32 {
    const big := Big24 { a: 1, b: 2, c: 3 }
    if bump_big24(big) != 101 { return 1 }
    // The callee wrote through the pointer it was handed. If that pointer was
    // this value rather than a copy of it, `big.a` is 101 here.
    if big.a != 1 { return 2 }
    return 0
}
"#,
        C_ABI_SHIM,
    );
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
}

#[test]
fn a_unit_variant_named_bare_is_its_value() {
    let ran = run_on_host(
        r#"
Key :: enum { LEFT = 200, RIGHT = 201 }

code :: func (k: Key) -> i32 { return k.match { .LEFT => 200, .RIGHT => 201 } }

@public main :: func () -> i32 {
    // Written bare — not the `.LEFT` shorthand, and not a call — which is the
    // path that used to reach codegen as `undef`.
    const k := Key.LEFT
    if code(k) != 200 { return 1 }
    if code(Key.RIGHT) != 201 { return 2 }
    let m: Key := Key.LEFT
    if code(m) != 200 { return 3 }
    return 0
}
"#,
    );
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
}

// A second shim, for the float classification: an aggregate whose eightbytes
// belong in the floating-point file rather than the integer one. The two
// conventions disagree about almost every case here — System V splits a
// 12-byte float struct into `<2 x float>, float` while AAPCS64 keeps a
// homogeneous one whole in `v0..v3` — so only running it proves either.
const C_FLOAT_ABI_SHIM: &str = r#"
#include <stdint.h>

typedef struct { float x, y; } F2;
typedef struct { float x, y, z; } F3;
typedef struct { double a, b, c; } D3;
typedef struct { float a; int32_t b; } FI;
typedef struct { double a; int64_t b; } DI;
typedef struct { int64_t a; double b; } ID;

float sum_f2(F2 v) { return v.x + v.y; }
F2 make_f2(float x, float y) { F2 v = { x, y }; return v; }
float sum_f3(F3 v) { return v.x + v.y + v.z; }
F3 make_f3(void) { F3 v = { 1.5f, 2.5f, 3.5f }; return v; }
// Three doubles: 24 bytes, past System V's limit and so on the stack, but a
// homogeneous aggregate on AArch64 and so still in registers.
double sum_d3(D3 v) { return v.a + v.b + v.c; }
D3 make_d3(void) { D3 v = { 10.5, 20.25, 30.125 }; return v; }
// Mixed eightbytes, in both orders: one integer register and one SSE, and
// which is which decides where each value is read from.
double sum_fi(FI v) { return (double)v.a + v.b; }
double sum_di(DI v) { return v.a + (double)v.b; }
double sum_id(ID v) { return (double)v.a + v.b; }
DI make_di(void) { DI v = { 1.25, 7 }; return v; }
// Past the floating-point registers, where an aggregate that needs more than
// are left goes to memory whole.
float f2_after7(double a, double b, double c, double d, double e, double f,
                double g, F2 v) {
    return (float)(a + b + c + d + e + f + g) + v.x + v.y;
}
"#;

#[test]
fn an_extern_c_float_aggregate_crosses_at_the_real_machine_convention() {
    let ran = run_on_host_with_c_shim(
        r#"
F2 :: #repr("c") struct { x: f32, y: f32 }
F3 :: #repr("c") struct { x: f32, y: f32, z: f32 }
D3 :: #repr("c") struct { a: f64, b: f64, c: f64 }
FI :: #repr("c") struct { a: f32, b: i32 }
DI :: #repr("c") struct { a: f64, b: i64 }
ID :: #repr("c") struct { a: i64, b: f64 }

sum_f2 :: extern("c") func (v: F2) -> f32
make_f2 :: extern("c") func (x: f32, y: f32) -> F2
sum_f3 :: extern("c") func (v: F3) -> f32
make_f3 :: extern("c") func () -> F3
sum_d3 :: extern("c") func (v: D3) -> f64
make_d3 :: extern("c") func () -> D3
sum_fi :: extern("c") func (v: FI) -> f64
sum_di :: extern("c") func (v: DI) -> f64
sum_id :: extern("c") func (v: ID) -> f64
make_di :: extern("c") func () -> DI
f2_after7 :: extern("c") func (
    a: f64, b: f64, c: f64, d: f64, e: f64, f: f64, g: f64, v: F2,
) -> f32

@public main :: func () -> i32 {
    const a := F2 { x: 1.5, y: 2.25 }
    if sum_f2(a) != 3.75 { return 1 }
    const ma := make_f2(4.5, 0.25)
    if ma.x != 4.5 { return 2 }
    if ma.y != 0.25 { return 3 }

    const b := F3 { x: 1.5, y: 2.5, z: 3.5 }
    if sum_f3(b) != 7.5 { return 4 }
    const mb := make_f3()
    if mb.x != 1.5 { return 5 }
    if mb.y != 2.5 { return 6 }
    if mb.z != 3.5 { return 7 }

    const c := D3 { a: 1.5, b: 2.25, c: 4.125 }
    if sum_d3(c) != 7.875 { return 8 }
    const mc := make_d3()
    if mc.a != 10.5 { return 9 }
    if mc.b != 20.25 { return 10 }
    if mc.c != 30.125 { return 11 }

    if sum_fi(FI { a: 1.5, b: 2 }) != 3.5 { return 12 }
    if sum_di(DI { a: 1.5, b: 2 }) != 3.5 { return 13 }
    if sum_id(ID { a: 2, b: 1.5 }) != 3.5 { return 14 }
    const md := make_di()
    if md.a != 1.25 { return 15 }
    if md.b != 7 { return 16 }

    if f2_after7(1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, F2 { x: 0.5, y: 0.25 }) != 28.75 { return 17 }
    return 0
}
"#,
        C_FLOAT_ABI_SHIM,
    );
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
}

/// **The System V x86-64 signatures are the ones a C compiler emits.**
///
/// This machine cannot run them, so the test is the declarations themselves,
/// each taken from `clang -S -emit-llvm` for the same C. They are what the
/// eightbyte classification comes to: the integer split, the SSE split, an
/// eightbyte of each, the `<2 x float>` that two floats in one eightbyte
/// become, `byval` past sixteen bytes, `sret` coming back, and the
/// demotion to memory of an aggregate the registers have no room left for.
#[test]
fn the_system_v_signatures_are_the_ones_a_c_compiler_emits() {
    let text = ir_for(
        "x86_64-unknown-linux-gnu",
        r#"
P16 :: #repr("c") struct { a: i64, b: i64 }
I12 :: #repr("c") struct { a: i64, b: i32 }
B24 :: #repr("c") struct { a: i64, b: i64, c: i64 }
F2 :: #repr("c") struct { x: f32, y: f32 }
F3 :: #repr("c") struct { x: f32, y: f32, z: f32 }
D2 :: #repr("c") struct { a: f64, b: f64 }
DI :: #repr("c") struct { a: f64, b: i64 }
ID :: #repr("c") struct { a: i64, b: f64 }

p16 :: extern("c") func (v: P16) -> i32
i12 :: extern("c") func (v: I12) -> i32
b24 :: extern("c") func (v: B24) -> i32
f2 :: extern("c") func (v: F2) -> i32
f3 :: extern("c") func (v: F3) -> i32
d2 :: extern("c") func (v: D2) -> i32
di :: extern("c") func (v: DI) -> i32
id :: extern("c") func (v: ID) -> i32
ret_i12 :: extern("c") func () -> I12
ret_b24 :: extern("c") func () -> B24
ret_f3 :: extern("c") func () -> F3
crowded :: extern("c") func (a: i64, b: i64, c: i64, d: i64, e: i64, v: P16) -> i32

@public main :: func () -> i32 {
    const z16 := P16 { a: 0, b: 0 }
    const zf2 := F2 { x: 0.0, y: 0.0 }
    return p16(z16)
        + i12(I12 { a: 0, b: 0 })
        + b24(B24 { a: 0, b: 0, c: 0 })
        + f2(zf2)
        + f3(F3 { x: 0.0, y: 0.0, z: 0.0 })
        + d2(D2 { a: 0.0, b: 0.0 })
        + di(DI { a: 0.0, b: 0 })
        + id(ID { a: 0, b: 0.0 })
        + ret_i12().b
        + cast.<i32>(ret_b24().a)
        + cast.<i32>(ret_f3().x)
        + crowded(0, 0, 0, 0, 0, z16)
}
"#,
    );
    for want in [
        // Two integer eightbytes, then one and a narrow one.
        "declare i32 @p16(i64, i64)",
        "declare i32 @i12(i64, i32)",
        // Past sixteen bytes: the stack, and the attribute that copies it.
        "declare i32 @b24(ptr byval(%B24)",
        // Two floats share an eightbyte and travel as one SSE register.
        "declare i32 @f2(<2 x float>)",
        "declare i32 @f3(<2 x float>, float)",
        "declare i32 @d2(double, double)",
        // One eightbyte of each, in both orders.
        "declare i32 @di(double, i64)",
        "declare i32 @id(i64, double)",
        // Coming back: one value, so a pair of eightbytes is a literal struct.
        "declare { i64, i32 } @ret_i12()",
        "declare { <2 x float>, float } @ret_f3()",
        "declare void @ret_b24(ptr sret(%B24)",
        // Five integers leave one register, and a two-eightbyte aggregate
        // needs two — so the whole thing goes to memory, never half of it.
        "declare i32 @crowded(i64, i64, i64, i64, i64, ptr byval(%P16)",
    ] {
        assert!(text.contains(want), "no `{want}` in:\n{text}");
    }
}

// ===< Closures (§5.5) >===

/// Build `src` into an executable, run it, and answer its exit status — `None`
/// when the runtime is not built, which every test that runs a program skips on.
fn run_status(src: &str) -> Option<i32> {
    crate::codegen::link::built_runtime()?;
    let mut session = Session::with_loader(Box::new(MemLoader::new().with("main", src)));
    // The host's target, which the program is linked and run on: `std`
    // declares what it calls per target (`std/os/libc.nest`).
    session.options.target = LlvmBackend::default()
        .target_info(None)
        .expect("the host resolves")
        .target();
    session.options.std_runtime = true;
    let file = session.load_entry("main").expect("entry loads");
    analyze(&mut session, file);
    assert!(!session.has_errors(), "{:#?}", session.diagnostics);
    let layouts = crate::ir::layout::Layouts::new(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        session.options.target,
    );
    let program = crate::lir::lower(
        &session.defs,
        &session.ir_meta,
        &session.linked,
        &layouts,
        &session.options,
        &session.lang_items,
        &session.sources,
    );
    let dir = std::env::temp_dir()
        .join(format!("nestc-run-tests-{}", std::process::id()))
        .join(format!("{:x}.{}", hash(src), unique()));
    std::fs::create_dir_all(&dir).unwrap();
    let object = dir.join("prog.o");
    let exe = dir.join("prog");
    let mut backend = LlvmBackend::default();
    backend.target_info(None).expect("the host resolves");
    crate::driver::write_object(
        &mut backend,
        &program,
        Some(&object),
        "main.nest",
        true,
        &crate::codegen::link::LinkOptions::default(),
    )
    .unwrap_or_else(|e| panic!("emitting:\n{e}"));
    crate::codegen::link::link(
        &[object],
        &exe,
        &crate::codegen::link::LinkOptions::default(),
    )
    .unwrap_or_else(|e| panic!("linking:\n{e}"));
    let ran = std::process::Command::new(&exe).status().expect("it runs");
    let _ = std::fs::remove_dir_all(&dir);
    ran.code()
}

/// A closure is called directly, through an `impl Func` parameter, and as a
/// trailing block — and a function pointer is passed where a closure is.
#[test]
fn a_closure_is_called_every_way_a_function_is() {
    let src = "apply :: func (f: impl Func(i32) -> i32, x: i32) -> i32 { return f(x) }\n\
               double :: func (x: i32) -> i32 { return x * 2 }\n\
               main :: func () -> i32 {\n\
                   const sq := { x in x * x }\n\
                   let a := apply(double, 3)\n\
                   let b := apply({ x in x + 1 }, 3)\n\
                   let c := apply({ x in x - 1 }, 3)\n\
                   return a + b + sq(3) + c\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 6 + 4 + 9 + 2);
    }
}

/// A closure shares the locals it names: a write inside it is seen outside,
/// and a write outside before the call is seen inside. A `[n]` copy is not.
#[test]
fn a_closure_shares_what_it_names_and_copies_what_it_lists() {
    let src = "main :: func () -> i32 {\n\
                   let mut count := 0\n\
                   const bump := { in count = count + 1 }\n\
                   bump()\n\
                   bump()\n\
                   let mut n := 10\n\
                   const shared := { x in x + n }\n\
                   const copied := { [n] x in x + n }\n\
                   n = 100\n\
                   return count + shared(1) + copied(1)\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 2 + 101 + 11);
    }
}

/// Each pass of a loop binds its own `let`, and a closure made on a pass keeps
/// that pass's binding rather than the last one's.
#[test]
fn a_closure_made_in_a_loop_keeps_its_own_pass() {
    let src = "run :: func (f: impl Func() -> i32) -> i32 { return f() }\n\
               main :: func () -> i32 {\n\
                   let mut sum := 0\n\
                   let mut i := 0\n\
                   while i < 3 {\n\
                       let v := i * 10\n\
                       sum = sum + run({ in v })\n\
                       i = i + 1\n\
                   }\n\
                   return sum\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 30);
    }
}

/// A closure in a generic function is generic with it, and one closure inside
/// another reaches what the outer one shares.
#[test]
fn a_closure_is_generic_with_its_function_and_nests() {
    let src = "call :: func <F: Func() -> i32> (f: F) -> i32 { return f() }\n\
               wrap :: func <T> (v: T, f: impl Func(T) -> i32) -> i32 {\n\
                   const g := { in f(v) }\n\
                   return call(g)\n\
               }\n\
               main :: func () -> i32 {\n\
                   let mut k := 1\n\
                   const outer := { in\n\
                       const inner := { in k = k * 5 }\n\
                       inner()\n\
                       k\n\
                   }\n\
                   return outer() + wrap(7) { x in x * 3 }\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 5 + 21);
    }
}

/// An `impl Func` return type is the closure the body returns, a generic one's
/// is instantiated with its caller's arguments, and a closure returned that way
/// keeps the local it shares alive after the function that bound it returned.
#[test]
fn a_function_returns_a_closure_as_impl_func() {
    let src = "make_adder :: func (n: i32) -> impl Func(i32) -> i32 { return { x in x + n } }\n\
               constant :: func <T> (v: T) -> impl Func() -> T { return { in v } }\n\
               counter :: func () -> impl Func() -> i32 {\n\
                   let mut c := 0\n\
                   return { in\n\
                       c = c + 1\n\
                       c\n\
                   }\n\
               }\n\
               apply :: func (f: impl Func(i32) -> i32, x: i32) -> i32 { return f(x) }\n\
               main :: func () -> i32 {\n\
                   const add5 := make_adder(5)\n\
                   const tick := counter()\n\
                   tick()\n\
                   tick()\n\
                   return add5(1) + apply(make_adder(10), 1) + constant(7)() + tick()\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 6 + 11 + 7 + 3);
    }
}

/// Closures of different types stored as one `*dyn Func(i32) -> i32` and
/// called through its vtable — directly, out of an array, and handed on to a
/// generic `impl Func` parameter.
#[test]
fn a_closure_is_stored_as_a_dyn_func() {
    let src = "apply :: func (f: impl Func(i32) -> i32, x: i32) -> i32 { return f(x) }\n\
               main :: func () -> i32 {\n\
                   let n := 10\n\
                   const a: *dyn Func(i32) -> i32 := &{ x in x + n }\n\
                   const b: *dyn Func(i32) -> i32 := &{ x in x * 3 }\n\
                   const fs: [2]*dyn Func(i32) -> i32 := .{ a, b }\n\
                   return fs[0](1) + fs[1](2) + apply(a, 5)\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 11 + 6 + 15);
    }
}

/// `Func.call` takes the arguments as the `Args` tuple (§5.5): on a closure, a
/// `*func`, a `*dyn Func`, a pointer to a closure, and a generic `F: Func`, with
/// a tuple written in place and one held in a local.
#[test]
fn func_call_takes_the_arguments_as_a_tuple() {
    let src = "apply :: func <F: Func(i32, i32) -> i32> (f: F, args: (i32, i32)) -> i32 { return f.call(args) }\n\
               twice :: func (x: i32) -> i32 { return x * 2 }\n\
               main :: func () -> i32 {\n\
                   let n := 1\n\
                   const add := { a: i32, b: i32 -> i32 in a + b + n }\n\
                   const t: (i32, i32) := (2, 3)\n\
                   const p: *func(i32) -> i32 := twice\n\
                   const d: *dyn Func(i32) -> i32 := &{ x in x + 100 }\n\
                   const unit := { in 7 }\n\
                   const r := &add\n\
                   return add.call((1, 1)) + add.call(t) + apply(add, (4, 4)) + p.call((5,)) + d.call((1,)) + unit.call(()) + r.call((0, 0))\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 3 + 6 + 9 + 10 + 101 + 7 + 1);
    }
}

/// `impl` may stand anywhere in a parameter's or the return type (§5.4):
/// behind a pointer, in a slice, in a tuple. A pointer to a callable — a
/// closure, or an `F: Func` — is called as the callable is.
#[test]
fn impl_stands_inside_a_parameter_s_and_the_return_type() {
    let src = "Shape :: trait { area :: func (self: *Self) -> i32 }\n\
               Sq :: struct { s: i32 }\n\
               impl Shape for Sq { area :: func (self: *Self) -> i32 { return self.s * self.s } }\n\
               Ct :: struct { n: i32 }\n\
               impl Shape for Ct { area :: func (self: *Self) -> i32 { return self.n } }\n\
               twice :: func (s: *impl Shape) -> i32 { return s.area() * 2 }\n\
               total :: func (xs: []impl Shape) -> i32 {\n\
                   let mut t := 0\n\
                   for x in xs { t = t + x.area() }\n\
                   return t\n\
               }\n\
               apply :: func (f: *impl Func(i32) -> i32, x: i32) -> i32 { return f(x) }\n\
               generic :: func <F: Func(i32) -> i32> (f: *F, x: i32) -> i32 { return f(x) }\n\
               make :: func (n: i32) -> *impl Func(i32) -> i32 { return &{ [n] x: i32 in x + n } }\n\
               pair :: func () -> (*impl Shape, impl Shape) { return (&Sq { s: 2 }, Ct { n: 5 }) }\n\
               main :: func () -> i32 {\n\
                   const q := Sq { s: 2 }\n\
                   const xs: [2]Sq := .{ Sq { s: 1 }, Sq { s: 2 } }\n\
                   const add := { x: i32 in x + 1 }\n\
                   const r := &add\n\
                   const m := make(10)\n\
                   const p := pair()\n\
                   return twice(&q) + total(xs[..]) + apply(&add, 1) + generic(&add, 2) + r(3) + m(1) + p.0.area() + p.1.area()\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 8 + 5 + 2 + 3 + 4 + 11 + 4 + 5);
    }
}

/// `==` and `!=` on two pointers compare the addresses.
#[test]
fn pointers_compare_by_address() {
    let src = "{ new } :: import <core/mem>\n\
               P :: struct { n: i32 }\n\
               main :: func () -> i32 {\n\
                   const a: *mut P := new.<P>()\n\
                   const b: *mut P := a\n\
                   const c: *mut P := new.<P>()\n\
                   let mut r := 0\n\
                   if a == b { r = r + 1 }\n\
                   if a != c { r = r + 2 }\n\
                   if a == c { r = r + 4 }\n\
                   return r\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 3);
    }
}

/// Specialization (§4.8) reaches through generic code: a method on a type
/// parameter found in a blanket impl is re-selected per instantiation, so a
/// type's own impl runs; and a **bounded** blanket impl beats a bare one where
/// its bound holds — here, chosen through a vtable, as `std/di` chooses one.
#[test]
fn a_more_specific_impl_wins_in_generic_code() {
    let src = "{ Default } :: import <core/default>\n\
               { transmute } :: import <core/mem>\n\
               Hook :: trait { hook :: func (self: *Self) -> i32 }\n\
               impl <T> Hook for T { hook :: func (self: *Self) -> i32 { return 1 } }\n\
               A :: struct { n: i32 }\n\
               impl Hook for A { hook :: func (self: *A) -> i32 { return 10 } }\n\
               run :: func <T> (v: *T) -> i32 { return v.hook() }\n\
               Fill :: trait { fill :: func (self: *Self) -> i32 }\n\
               impl <T> Fill for T { fill :: func (self: *Self) -> i32 { return 100 } }\n\
               impl <T: Default> Fill for T { fill :: func (self: *Self) -> i32 { return 1000 } }\n\
               D :: struct { n: i32 }\n\
               impl Default for D { default :: func () -> D { return D { n: 0 } } }\n\
               main :: func () -> i32 {\n\
                   const a := A { n: 0 }\n\
                   const b := D { n: 0 }\n\
                   const x: *dyn Fill := &b\n\
                   const y: *dyn Fill := &a\n\
                   return run(&a) + run(&b) + (x.fill() + y.fill()) / 100\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 10 + 1 + 11);
    }
}

/// Two `*dyn Func` types with different signatures are two object types: each
/// gets its own vtable layout. Keyed without their pins, both calls went
/// through whichever signature was laid out first.
#[test]
fn dyn_funcs_of_different_signatures_do_not_share_a_vtable() {
    let src = "Big :: struct { a: i64, b: i64, c: i64 }\n\
               main :: func () -> i32 {\n\
                   const f: *dyn Func(i64) -> Big := &{ x: i64 -> Big in Big { a: x, b: 2, c: 3 } }\n\
                   const g: *dyn Func(i32, i32) -> i32 := &{ x: i32, y: i32 -> i32 in x * y }\n\
                   const r := f(1)\n\
                   return cast.<i32>(r.a + r.b + r.c) + g(4, 5)\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 6 + 20);
    }
}

/// `F.Args` of a bare `Func` bound passes through generic code as itself — not
/// a one-element tuple of it — and `f.call(a)` spreads it at the end.
#[test]
fn unpinned_func_args_forward_through_generics() {
    let src = "inner :: func <F: Func> (f: F, a: F.Args) -> F.Output { return f.call(a) }\n\
               outer :: func <F: Func> (f: F, a: F.Args) -> F.Output { return inner(f, a) }\n\
               main :: func () -> i32 {\n\
                   const n := 1\n\
                   const g := { in outer({ x: i32, y: i32 -> i32 in x + y + n }, (2, 3)) }\n\
                   return inner({ x: i32, y: i32 -> i32 in x * y }, (2, 3)) + g()\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 12);
    }
}

/// What an `impl Func` return type turned out to be is stored as a `*dyn Func`
/// like any closure is.
#[test]
fn an_impl_func_return_is_stored_as_a_dyn_func() {
    let src = "make_adder :: func (n: i32) -> impl Func(i32) -> i32 { return { x in x + n } }\n\
               main :: func () -> i32 {\n\
                   const f: *dyn Func(i32) -> i32 := &make_adder(3)\n\
                   return f(4)\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 7);
    }
}

/// A call through a `*extern("c") func` crosses at the C convention: a 24-byte
/// aggregate goes through memory both ways, as the definition expects. Passed
/// the way a Nest aggregate is, it crashed.
#[test]
fn a_call_through_a_c_function_pointer_uses_the_c_convention() {
    let src = "Big :: #repr(\"C\") struct { a: i64, b: i64, c: i64 }\n\
               make :: extern(\"c\") func (x: i64) -> Big { return Big { a: x, b: x * 2, c: x * 3 } }\n\
               total :: extern(\"c\") func (b: Big) -> i64 { return b.a + b.b + b.c }\n\
               main :: func () -> i32 {\n\
                   const mk: *extern(\"c\") func(i64) -> Big := make\n\
                   const sum: *extern(\"c\") func(Big) -> i64 := total\n\
                   return cast.<i32>(sum(mk(2)))\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 12);
    }
}

// ===< Generic default methods and adapter impls (§5.4, §10.4) >===
//
// What an iterator adapter needs of the language, each on its own: a default
// method with generics of its own whose bounds name `Self.Item`, an impl whose
// parameter is fixed only by its bounds, and associated types written through
// another parameter.

/// `T.Item` and `F.Output` written in a signature are what the bound pinned
/// them to, not opaque parameters of their own.
#[test]
fn a_pinned_projection_in_a_signature_is_its_pinned_type() {
    let src = r#"
H :: trait {
    Item :: type
    get :: func (self: *Self) -> Self.Item
}
S :: struct { v: i32 }
impl H for S {
    Item :: i32
    get :: func (self: *S) -> i32 { return self.v }
}
item :: func <T: H.<Item = i32>> (t: T) -> T.Item { return t.get() + 1 }
call :: func <F: Func(i32) -> i32> (f: F) -> F.Output { return f(1) }
main :: func () -> i32 {
    return item(S { v: 6 }) + call({ x in x + 2 })
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 7 + 3);
    }
}

/// A default method's own bound names `Self.Item`, and at a call it is the
/// receiver's `Item` — so the closure's parameter is an `i32`.
#[test]
fn a_default_methods_bound_sees_the_receivers_associated_type() {
    let src = r#"
T1 :: trait {
    Item :: type
    get :: func (self: *Self) -> Self.Item
    twice :: func <F: Func(Self.Item) -> i32> (self: *Self, f: F) -> i32 { return f(self.get()) * 2 }
}
S :: struct { v: i32 }
impl T1 for S {
    Item :: i32
    get :: func (self: *S) -> i32 { return self.v }
}
main :: func () -> i32 {
    const s := S { v: 5 }
    return s.twice({ x in x + 1 })
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 12);
    }
}

/// An impl whose parameter only a bound fixes: `B` is the closure's result,
/// through `F: Func(I.Item) -> B`, and a default method reached through the
/// impl sees it — which is Rust's `Map`, written in Nest.
#[test]
fn an_impl_parameter_fixed_by_a_bound_reaches_a_default_method() {
    let src = r#"
It :: trait {
    Item :: type
    next :: func (self: *mut Self) -> Option.<Self.Item>
    mapped :: func <B, F: Func(Self.Item) -> B> (self: Self, f: F) -> Mapped.<Self, F> {
        return Mapped.<Self, F> { it: self, f: f }
    }
    total :: func (self: Self) -> i32 {
        let mut it := self
        let mut acc := 0
        loop {
            it.next().match {
                .some(x) => { acc = acc + 1 },
                .none => { break },
            }
        }
        return acc
    }
}
Mapped :: struct <I, F> { it: I, f: F }
impl <I: It, B, F: Func(I.Item) -> B> It for Mapped.<I, F> {
    Item :: B
    next :: func (self: *mut Mapped.<I, F>) -> Option.<B> {
        return self.it.next().match {
            .some(x) => .some(self.f(x)),
            .none => .none,
        }
    }
}
Count :: struct { n: i32, end: i32 }
impl It for Count {
    Item :: i32
    next :: func (self: *mut Count) -> Option.<i32> {
        if self.n >= self.end { return .none }
        self.n = self.n + 1
        return .some(self.n)
    }
}
main :: func () -> i32 {
    let mut m := Count { n: 0, end: 3 }.mapped({ x in x * 10 })
    const first := m.next().match { .some(v) => v, .none => 0 }
    return first + m.total()
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 10 + 2);
    }
}

/// An impl's associated type written through one of its parameters, and a
/// tuple of them: `Item :: I.Item`, `Item :: (usize, I.Item)`.
#[test]
fn an_impl_binds_its_associated_type_through_a_parameter() {
    let src = r#"
{ Iterator } :: import <core/iter>
Pairs :: struct <I> { it: I, n: usize }
impl <I: Iterator> Iterator for Pairs.<I> {
    Item :: (usize, I.Item)
    next :: func (self: *mut Pairs.<I>) -> Option.<(usize, I.Item)> {
        return self.it.next().match {
            .some(x) => {
                self.n = self.n + 1
                return .some((self.n, x))
            },
            .none => .none,
        }
    }
}
main :: func () -> i32 {
    const xs: []i32 := [_]i32 { 7, 8 }
    let mut p := Pairs { it: xs.into_iter(), n: 0 }
    p.next()
    return p.next().match { .some(v) => cast.<i32>(v.0) + v.1, .none => 0 }
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 2 + 8);
    }
}

/// `p.0` on a closure parameter nothing has typed yet waits for the tuple, as
/// a named field does.
#[test]
fn a_tuple_index_on_an_unknown_base_waits_for_it() {
    let src = "main :: func () -> i32 {\n\
                   const f := { p in p.0 + 1 }\n\
                   return f((4, 5))\n\
               }\n";
    if let Some(code) = run_status(src) {
        assert_eq!(code, 5);
    }
}

/// Every adapter and consumer `core/iter` gives an iterator, run once each.
#[test]
fn the_iterator_adapters_and_consumers_run() {
    let src = r#"
{ Iterator } :: import <core/iter>

main :: func () -> i32 {
    const xs: []i32 := [_]i32 { 1, 2, 3, 4, 5, 6 }
    let mut fails := 0
    if xs.into_iter().map({ x in x * 10 }).fold(0, { a, x in a + x }) != 210 { fails = fails + 1 }
    if xs.into_iter().filter({ x in x % 2 == 0 }).count() != 3 { fails = fails + 2 }
    if xs.into_iter().enumerate().fold(0, { a, p in a + cast.<i32>(p.0) * p.1 }) != 70 { fails = fails + 4 }
    if xs.into_iter().skip(2).take(2).fold(0, { a, x in a + x }) != 7 { fails = fails + 8 }
    if (0..<10).step(3).fold(0, { a, x in a + x }) != 18 { fails = fails + 16 }
    if xs.into_iter().chain(xs.into_iter()).count() != 12 { fails = fails + 32 }
    if xs.into_iter().zip(xs.into_iter().skip(1)).fold(0, { a, p in a + p.0 * p.1 }) != 70 { fails = fails + 64 }
    if not xs.into_iter().any({ x in x > 5 }) { fails = fails + 128 }
    if xs.into_iter().all({ x in x > 1 }) { fails = fails + 256 }
    const f := xs.into_iter().find({ x in x > 3 }).match { .some(v) => v, .none => 0 }
    if f != 4 { fails = fails + 512 }
    let mut total := 0
    xs.into_iter().each() { x in total = total + x }
    if total != 21 { fails = fails + 1024 }
    return fails
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 0, "each bit is one failed check");
    }
}

/// `Trait.member(args)` inside a generic function whose `Self` is one of its
/// parameters: the impl is the instantiation's, chosen at monomorphization,
/// and the member's own bound sees `Self.Item` as that impl's `Item`.
#[test]
fn a_static_trait_call_through_a_bound_reaches_the_instantiations_impl() {
    let src = r#"
{ Iterator } :: import <core/iter>
FromIt :: trait {
    Item :: type
    from_it :: func <I: Iterator.<Item = Self.Item>> (it: I) -> Self
}
Sum :: struct { total: i32 }
impl FromIt for Sum {
    Item :: i32
    from_it :: func <I: Iterator.<Item = i32>> (it: I) -> Sum {
        return Sum { total: it.fold(0, { a, x in a + x }) }
    }
}
gather :: func <I: Iterator, C: FromIt.<Item = I.Item>> (it: I) -> C {
    return FromIt.from_it(it)
}
main :: func () -> i32 {
    const xs: []i32 := [_]i32 { 1, 2, 3 }
    const s: Sum := gather(xs.into_iter().map({ x in x * 2 }))
    return s.total
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 12);
    }
}

/// A bound naming a trait declared **further down** the file still gives the
/// parameter that trait's associated types, and a default method's static call
/// through it reaches the instantiation's impl.
#[test]
fn a_bound_on_a_trait_declared_later_projects_its_associated_types() {
    let src = r#"
Src :: trait {
    Item :: type
    get :: func (self: *Self) -> Self.Item
    into :: func <C: Mk.<Item = Self.Item>> (self: *Self) -> C {
        return Mk.mk(self.get())
    }
}
Mk :: trait {
    Item :: type
    mk :: func (x: Self.Item) -> Self
}
W :: struct { v: i32 }
impl Mk for W {
    Item :: i32
    mk :: func (x: i32) -> W { return W { v: x } }
}
S :: struct { v: i32 }
impl Src for S {
    Item :: i32
    get :: func (self: *S) -> i32 { return self.v }
}
main :: func () -> i32 {
    const s := S { v: 9 }
    const w: W := s.into()
    return w.v
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 9);
    }
}

/// `collect` into a `Vec`, named by a turbofish or by the context; `iter()` on
/// a slice and on a `Vec`; and `for` straight over an adapter chain.
#[test]
fn an_iterator_collects_into_a_vec_and_a_for_walks_a_chain() {
    let src = r#"
{ Iterator } :: import <core/iter>
{ Vec } :: import <std/collections>

main :: func () -> i32 {
    const xs: []i32 := [_]i32 { 1, 2, 3, 4 }
    let mut fails := 0
    const v := xs.iter().filter({ x in x % 2 == 0 }).map({ x in x * 10 }).collect.<Vec.<i32>>()
    if v.len() != 2 { fails = fails + 1 }
    const w: Vec.<i32> := xs.iter().collect()
    if w.len() != 4 { fails = fails + 2 }
    let mut s := 0
    for x in v.iter().map({ x in x + 1 }) { s = s + x }
    if s != 62 { fails = fails + 4 }
    for x in xs { s = s + x }
    for i in 0..<3 { s = s + i }
    if s != 75 { fails = fails + 8 }
    return fails
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 0, "each bit is one failed check");
    }
}

// ===< `<const N>` in closures, and `impl` returns in a generic `impl` >===

/// A closure reads its function's `<const N>` as a copy made where it is
/// written — per instantiation, through a nested closure, and after it escapes.
/// It used to read nothing at all and compute with the wrong value.
#[test]
fn a_closure_reads_its_functions_const_parameter() {
    let src = r#"
scale :: func <const N: i32> (x: i32) -> i32 {
    const f := { v in v * N }
    return f(x)
}
nested :: func <const N: i32> () -> i32 {
    const outer := { in
        const inner := { v in v + N }
        inner(1)
    }
    return outer()
}
maker :: func <const N: i32> () -> impl Func(i32) -> i32 {
    return { v in v - N }
}
main :: func () -> i32 {
    const m := maker.<2>()
    return scale.<3>(4) + scale.<5>(2) + nested.<7>() + m(10)
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 12 + 10 + 8 + 8);
    }
}

/// A method of a generic `impl` may return `impl Func` over the impl's
/// parameters as well as its own; each instantiation is its own hidden type.
#[test]
fn an_impl_return_type_is_generic_over_the_enclosing_impl() {
    let src = r#"
Box :: struct <T> { v: T }
impl <T> Box.<T> {
    getter :: func (self: *Box.<T>) -> impl Func() -> T {
        const v := self.v
        return { in v }
    }
    pair :: func <U> (self: *Box.<T>, u: U) -> impl Func() -> (T, U) {
        const v := self.v
        return { in (v, u) }
    }
}
main :: func () -> i32 {
    const a := Box { v: 7 }
    const b := Box { v: cast.<i64>(30) }
    const ga := a.getter()
    const gb := b.getter()
    const p := a.pair(true)()
    const q := if p.1 { 1 } else { 0 }
    return ga() + cast.<i32>(gb()) + p.0 + q
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 7 + 30 + 7 + 1);
    }
}

// ===< Closures in a trait's default body >===

/// A closure written in a default body is instantiated per `Self`, like the
/// body: its signature, its captures and a nested closure may all say
/// `Self.Item`, and two implementing types get two closures.
#[test]
fn a_closure_in_a_default_body_is_instantiated_per_self() {
    let src = r#"
Source :: trait {
    Item :: type
    get :: func (self: *Self) -> Self.Item
    twice :: func (self: *Self) -> (Self.Item, Self.Item) {
        const f := { x in (x, x) }
        return f(self.get())
    }
    held :: func (self: *Self) -> Self.Item {
        const v := self.get()
        const outer := { in
            const inner := { in v }
            inner()
        }
        return outer()
    }
    pick :: func <B, F: Func(Self.Item) -> B> (self: *Self, f: F) -> B {
        const g := { x: Self.Item in f(x) }
        return g(self.get())
    }
}

A :: struct { v: i32 }
impl Source for A {
    Item :: i32
    get :: func (self: *A) -> i32 { return self.v }
}

B :: struct { v: u8 }
impl Source for B {
    Item :: u8
    get :: func (self: *B) -> u8 { return self.v }
}

main :: func () -> i32 {
    const a := A { v: 7 }
    const b := B { v: 3 }
    const p := a.twice()
    const q := b.twice()
    const w := b.pick({ x in cast.<i32>(x) * 10 })
    return p.0 + p.1 + cast.<i32>(q.0 + q.1) + a.held() + cast.<i32>(b.held()) + w
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 14 + 6 + 7 + 3 + 30);
    }
}

// ===< `Sized`, and iterators as trait objects >===

/// `Iterator`'s adapters are `<Self: Sized>`, so `*mut dyn Iterator.<Item = T>`
/// is a type: `next` goes through the vtable, and the adapters reach it through
/// `impl Iterator for *mut I`.
#[test]
fn an_iterator_is_a_trait_object() {
    let src = r#"
{ Iterator } :: import <core/iter>

Count :: struct { n: i32 }
impl Iterator for Count {
    Item :: i32
    next :: func (self: *mut Count) -> Option.<i32> {
        if self.n == 0 { return .none }
        self.n = self.n - 1
        return .some(self.n)
    }
}

total :: func (it: *mut dyn Iterator.<Item = i32>) -> i32 {
    let mut sum := 0
    loop {
        it.next().match {
            .some(x) => { sum = sum + x },
            .none => { break },
        }
    }
    return sum
}

doubled :: func (it: *mut dyn Iterator.<Item = i32>) -> i32 {
    return it.map({ x in x * 2 }).fold(0, { a, x in a + x })
}

main :: func () -> i32 {
    const xs := [_]i32 { 1, 2, 3 }
    let mut a := xs[..].iter()
    let mut c := Count { n: 4 }
    let mut d := Count { n: 3 }
    return total(&mut a) + total(&mut c) + doubled(&mut d)
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 6 + 6 + 6);
    }
}

/// A method called on `*dyn T.<Assoc = X>` answers in `X`, not in the trait's
/// own `Self.Assoc`.
#[test]
fn a_dyn_call_sees_the_objects_associated_types() {
    let src = r#"
Get :: trait {
    Out :: type
    get :: func (self: *Self) -> Self.Out
}
Pair :: struct { a: i64, b: i64 }
impl Get for Pair {
    Out :: (i64, i64)
    get :: func (self: *Pair) -> (i64, i64) { return (self.a, self.b) }
}
main :: func () -> i32 {
    const p := Pair { a: 40, b: 2 }
    const g: *dyn Get.<Out = (i64, i64)> := &p
    const v := g.get()
    return cast.<i32>(v.0 + v.1)
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 42);
    }
}

// ===< More adapters and consumers >===

/// `reduce`, `last`, `max_by`/`min_by`, `take_while`/`skip_while`,
/// `peekable`, `flat_map` and `flatten`. A closure's parameters come from
/// the method's bound even when the body calls a trait method on them
/// (`a.cmp(b)`), and an impl method is generic over the impl parameters its
/// signature never names (`Flatten`'s `U`).
#[test]
fn the_further_iterator_methods_run() {
    let src = r#"
{ Iterator } :: import <core/iter>
{ Ord } :: import <core/cmp>

is :: func (o: Option.<i32>, want: i32) -> bool {
    return o.match {
        .some(v) => v == want,
        .none => false,
    }
}

main :: func () -> i32 {
    const xs := [_]i32 { 3, 1, 4, 1, 5 }
    let mut fails := 0
    if not is(xs[..].iter().reduce({ a, b in a + b }), 14) { fails = fails + 1 }
    if not is(xs[..].iter().last(), 5) { fails = fails + 2 }
    if not is(xs[..].iter().max_by({ a, b in a.cmp(b) }), 5) { fails = fails + 4 }
    if not is(xs[..].iter().min_by({ a, b in a.cmp(b) }), 1) { fails = fails + 8 }
    if xs[..].iter().take_while({ x in x != 4 }).count() != 2 { fails = fails + 16 }
    if xs[..].iter().skip_while({ x in x != 4 }).fold(0, { a, x in a + x }) != 10 { fails = fails + 32 }
    let mut p := xs[..].iter().peekable()
    if not is(p.peek(), 3) { fails = fails + 64 }
    if not is(p.next(), 3) { fails = fails + 128 }
    if not is(p.next(), 1) { fails = fails + 256 }
    const ys := [_]i32 { 1, 2 }
    if xs[..].iter().flat_map({ x in ys[..] }).count() != 10 { fails = fails + 512 }
    const empty := [_]i32 {}
    if empty[..].iter().reduce({ a, b in a + b }).match { .some(v) => true, .none => false } { fails = fails + 1024 }
    const a := [_]i32 { 1, 2 }
    const b := [_]i32 { 3 }
    const vv := [_][]i32 { a[..], b[..] }
    if vv[..].iter().flatten().fold(0, { acc, x in acc * 10 + x }) != 123 { fails = fails + 2048 }
    return fails
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 0);
    }
}

/// `<Self.Item: Ord>` (§3.4): `max`/`min` take the order from the elements,
/// a receiver whose `Item` is a bounded parameter proves it through its bound,
/// and a user trait may bound its own associated type the same way.
#[test]
fn a_bound_on_an_associated_type_of_self() {
    let src = r#"
{ Iterator } :: import <core/iter>
{ Ord } :: import <core/cmp>

top :: func <T: Ord, I: Iterator.<Item = T>> (it: I) -> Option.<T> {
    return it.max()
}

Pick :: trait {
    Out :: type
    two :: func (self: *Self) -> (Self.Out, Self.Out)
    larger :: func <Self.Out: Ord> (self: *Self) -> Self.Out {
        const p := self.two()
        return p.0.cmp(p.1).match {
            .less => p.1,
            _ => p.0,
        }
    }
}
P :: struct { a: i32, b: i32 }
impl Pick for P {
    Out :: i32
    two :: func (self: *P) -> (i32, i32) { return (self.a, self.b) }
}

main :: func () -> i32 {
    const xs := [_]i32 { 3, 1, 4, 1, 5 }
    const hi := xs[..].iter().max().match { .some(v) => v, .none => 100 }
    const lo := xs[..].iter().min().match { .some(v) => v, .none => 100 }
    const t := top(xs[..].iter()).match { .some(v) => v, .none => 100 }
    const p := P { a: 2, b: 9 }
    return hi + lo * 10 + t * 20 + p.larger() * 2
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 5 + 10 + 100 + 18);
    }
}

// ===< f128 >===

/// `f128` works on every target: its arithmetic, comparisons (a NaN unordered)
/// and conversions are the runtime's software binary128, so nothing depends on
/// libcalls a platform may not have (`__addtf3` is not on macOS), and it
/// prints its own exact shortest digits.
#[test]
fn f128_computes_compares_converts_and_prints() {
    let src = r#"
{ Buf, start, end, Display } :: import <core/fmt>

show :: func (v: f128) -> str {
    let mut b: Buf := start()
    v.display(&mut b)
    return end(&mut b)
}

main :: func () -> i32 {
    let mut fails := 0
    const a: f128 := 1.5
    const b: f128 := 2.25
    if a + b != 3.75 { fails = fails + 1 }
    if b - a != 0.75 { fails = fails + 1 }
    if a * b != 3.375 { fails = fails + 1 }
    if b / a != 1.5 { fails = fails + 1 }
    if not (a < b) || a >= b || not (a <= a) || a > b { fails = fails + 1 }
    const third := cast.<f128>(1) / cast.<f128>(3)
    if show(third) != "0.3333333333333333333333333333333333" { fails = fails + 1 }
    if cast.<f64>(third) != 1.0 / 3.0 { fails = fails + 1 }
    if cast.<i32>(cast.<f128>(-7.9)) != -7 { fails = fails + 1 }
    if cast.<f32>(cast.<f128>(0.1)) != cast.<f32>(0.1) { fails = fails + 1 }
    if cast.<f128>(10) % cast.<f128>(4) != 2.0 { fails = fails + 1 }
    if show(0.0 - a) != "-1.5" { fails = fails + 1 }
    if show(cast.<f128>(1e20)) != "1e20" { fails = fails + 1 }
    const nan := cast.<f128>(0) / cast.<f128>(0)
    if nan == nan || not (nan != nan) { fails = fails + 1 }
    if f"{third:.3}" != "0.333" { fails = fails + 1 }
    return fails
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 0);
    }
}

/// A `distinct` type with no impl of its own answers a bound with its
/// representation's impl (§2.4) — through a generic function too, where
/// monomorphization picks the impl, not only in a direct method call.
#[test]
fn a_distinct_type_answers_a_bound_with_its_representation_s_impl() {
    let src = r#"
Show :: trait { show :: func (self: Self) -> i32 }
impl Show for i64 { show :: func (self: i64) -> i32 { return 3 } }
Meters :: distinct i64
take :: func <T: Show> (x: T) -> i32 { return x.show() }
main :: func () -> i32 {
    const x: isize := 5
    const m: Meters := cast.<Meters>(4)
    return take(x) + take(m) + take(7) + m.show()
}
"#;
    if let Some(code) = run_status(src) {
        assert_eq!(code, 12);
    }
}

/// `Kind` has `==`: at run time, on payload kinds (compared by the types
/// they carry), and `#const` in a type-dependent `comptime if`.
#[test]
fn reflection_kinds_compare_with_eq() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // ints(P): a and d are not `Int` (d is `Uint`), so 1 (a) -> 16.
    // 1 + 2 + 4 + 8 + 16 + 32 = 63.
    links_and_runs(
        "{ type_info, Kind } :: import <core/reflect>
         P :: struct { a: i32, b: f64, c: *i32, d: u8 }
         ints :: func <T> (v: T) -> i32 {
          let mut t: i32 := 0
          comptime for m in type_info.<T>().members {
            comptime if m.kind == Kind.Int { t = t + 16 }
          }
          return t
         }
         main :: func () -> i32 {
          let mut r: i32 := 0
          if type_info.<i32>().kind == Kind.Int { r = r + 1 }
          if type_info.<i32>().kind != Kind.Float { r = r + 2 }
          if type_info.<*i32>().kind == type_info.<*i32>().kind { r = r + 4 }
          if type_info.<*i32>().kind != type_info.<*u8>().kind { r = r + 8 }
          let x: i32 := 1
          r = r + ints(P { a: 1, b: 2.0, c: &x, d: 3 })
          if type_info.<[2]i32>().kind != type_info.<[3]i32>().kind { r = r + 32 }
          return r
         }
",
        63,
    );
}

/// Literals meeting `v.[m]` take the member's type in each copy: an integer
/// literal may be a float member, a float literal a float member.
#[test]
fn literal_operands_of_members_take_the_member_type() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // F { a: 1.0, b: 2.5 } -> a 1.0 + 1 + 1.5 = 3.5, b 5.0; 3.5 * 2 + 5.0 = 12.
    // I { a: 3 } -> 3 + 1 = 4. 12 + 4 = 16.
    links_and_runs(
        "{ type_info } :: import <core/reflect>
         F :: struct { a: f64, b: f64 }
         I :: struct { a: i32 }
         addf :: func <T> (v: T) -> T {
          let mut out := v
          comptime for m in type_info.<T>().members { out.[m] = v.[m] + 1 + 1.5 }
          return out
         }
         addi :: func <T> (v: T) -> T {
          let mut out := v
          comptime for m in type_info.<T>().members { out.[m] = v.[m] + 1 }
          return out
         }
         main :: func () -> i32 {
          let f := addf(F { a: 1.0, b: 2.5 })
          let i := addi(I { a: 3 })
          return cast.<i32>(f.a * 2.0 + f.b) + i.a
         }
",
        16,
    );
}

/// `v[i]` and `v.[m][i]` on values known only per copy: arrays, slices,
/// pointers to arrays and a user `Index` impl, read and written.
#[test]
fn indexing_values_known_per_copy() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // L: xs[0] + xs[2] = 1 + 3, ys[0] + ys[2] = 10 + 30, p[0] + p[2] = 1 + 3;
    // M: G's index is always its base, 10 + 10; + 2 -> 70. bump writes
    // xs[1] = 9: 1 + 9 + 3 = 13. w[1] = 20, first(a) = a[1] = 2.
    // 70 + 13 + 20 + 2 = 105. Below 256: unix truncates exit statuses.
    links_and_runs(
        "{ type_info } :: import <core/reflect>
         { Index } :: import <core/ops>
         G :: struct { base: i64 }
         impl Index.<usize> for G {
          Output :: i64
          index :: func (self: *Self, i: usize) -> *i64 {
            return &self.base
          }
         }
         L :: struct { xs: [3]i64, ys: []i64, p: *[3]i64 }
         M :: struct { g: G }
         ends :: func <T> (v: T) -> i64 {
          let mut t: i64 := 0
          comptime for m in type_info.<T>().members { t = t + v.[m][0] + v.[m][2] }
          return t
         }
         bump :: func <T> (v: *mut T) {
          comptime for m in type_info.<T>().members {
            comptime if m.size == 24 { v.[m][1] = 9 }
          }
         }
         first :: func <T> (v: T) -> i64 {
          comptime if type_info.<T>().size == 24 { return v[1] } else { return 0 }
         }
         main :: func () -> i32 {
          let a := [3]i64 { 1, 2, 3 }
          let w := [3]i64 { 10, 20, 30 }
          let mut l := L { xs: a, ys: w[..], p: &a }
          let g := ends(l) + ends(M { g: G { base: 10 } }) + 2
          bump(&mut l)
          return cast.<i32>(g + l.xs[0] + l.xs[1] + l.xs[2] + w[1] + first(a))
         }
",
        105,
    );
}

/// Calls found only per copy pass arguments by name, leave defaulted ones
/// out, and call methods generic beyond their receiver: inherent and trait
/// methods on `v.[m]` and on a `v: T`, generic arguments written or told from
/// the arguments.
#[test]
fn per_copy_calls_take_named_default_and_generic_args() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // Per member of `k`: scale(by: 2) = 2k + 1, scale(3, plus: 0) = 3k,
    // pick.<i64>(4) = 4, conv.<i32>() = k + 4, has(7) = k + 8,
    // twice(true) = 2k + 1, twice.<u16>(1) = 2k + 2: 11k + 20, so 31 + 130.
    // g(A { k: 3 }): scale(plus: 10, by: 1) = 13, conv.<u8>() = 4. 161 + 17.
    links_and_runs(
        "{ type_info } :: import <core/reflect>
         { size_of } :: import <core/mem>
         Tr :: trait { twice :: func <U> (self: *Self, u: U) -> i64 }
         A :: struct { k: i64 }
         impl A {
          scale :: func (self: *Self, by: i64, plus: i64 := 1) -> i64 { return self.k * by + plus }
          pick :: func <U> (self: *Self, u: U) -> U { return u }
          conv :: func <U> (self: *Self) -> i64 { return self.k + cast.<i64>(size_of.<U>()) }
          has :: func <U> (self: *Self, u: U) -> i64 { return self.k + cast.<i64>(size_of.<U>()) }
         }
         impl Tr for A {
          twice :: func <U> (self: *Self, u: U) -> i64 {
            return self.k * 2 + cast.<i64>(size_of.<U>())
          }
         }
         S :: struct { a: A, b: A }
         f :: func <T> (v: T) -> i64 {
          let mut t: i64 := 0
          comptime for m in type_info.<T>().members {
            t = t + v.[m].scale(by: 2) + v.[m].scale(3, plus: 0) + v.[m].pick.<i64>(4)
            t = t + v.[m].conv.<i32>() + v.[m].has(7) + v.[m].twice(true) + v.[m].twice.<u16>(1)
          }
          return t
         }
         g :: func <T> (v: T) -> i64 {
          comptime if type_info.<T>().size == 8 {
            return v.scale(plus: 10, by: 1) + v.conv.<u8>()
          } else { return 0 }
         }
         main :: func () -> i32 {
          return cast.<i32>(f(S { a: A { k: 1 }, b: A { k: 10 } }) + g(A { k: 3 }))
         }
",
        178,
    );
}

/// Named and defaulted arguments on calls through a `<trait Tr>` parameter's
/// bound and through a `*dyn Tr` of it.
#[test]
fn trait_generic_calls_take_named_and_default_args() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // show(by: 2) = 4 * 2 + 1, show(3) = 4 * 3 + 1: 22, twice: 44.
    links_and_runs(
        "Show :: trait { show :: func (self: *Self, by: i32, plus: i32 := 1) -> i32 }
         impl Show for i32 {
          show :: func (self: *Self, by: i32, plus: i32 := 1) -> i32 { return self.* * by + plus }
         }
         call :: func <trait Tr, T: Tr> (x: *T) -> i32 { return x.show(by: 2) + x.show(3) }
         viad :: func <trait Tr> (d: *dyn Tr) -> i32 { return d.show(by: 2) + d.show(3) }
         main :: func () -> i32 {
          let four: i32 := 4
          return call.<Show, i32>(&four) + viad.<Show>(&four)
         }
",
        44,
    );
}

/// `v.[m][i]` on a type with both an `Index` impl and an inherent method
/// named `index` calls the impl's; `v.[m].index()` still calls the inherent
/// method.
#[test]
fn per_copy_indexing_picks_the_index_impl() {
    let Some(_) = crate::codegen::link::built_runtime() else {
        return;
    };
    // g[0] = base = 7, g.index() = 100: 107.
    links_and_runs(
        "{ type_info } :: import <core/reflect>
         { Index } :: import <core/ops>
         G :: struct { base: i64 }
         impl G { index :: func (self: *Self) -> i64 { return 100 } }
         impl Index.<usize> for G {
          Output :: i64
          index :: func (self: *Self, i: usize) -> *i64 { return &self.base }
         }
         M :: struct { g: G }
         f :: func <T> (v: T) -> i64 {
          let mut t: i64 := 0
          comptime for m in type_info.<T>().members { t = t + v.[m][0] + v.[m].index() }
          return t
         }
         main :: func () -> i32 { return cast.<i32>(f(M { g: G { base: 7 } })) }
",
        107,
    );
}
