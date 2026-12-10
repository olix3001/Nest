//! GC safepoints, and the live pointer set each one carries (§6).
//!
//! The collector needs two things: to know when it may run, and to know which
//! stack slots hold references when it does. This pass answers both, over the
//! finished CFG, because both are questions about the graph — where control can
//! reach a collection, and what a later block will still read.
//!
//! ### Where a safepoint goes
//!
//! Three places, and §6 names all three:
//!
//! - **A call.** Collection may happen inside the callee.
//! - **An allocation.** `new` / `make` are the ordinary reason a collection
//!   starts, and `gc_collect` asks for one outright.
//! - **A loop's back edge.** Without it a loop that calls nothing and allocates
//!   nothing is a region the collector can never interrupt.
//!
//! Each is a point control *passes through*, so the safepoint sits on the
//! statement or the terminator itself rather than becoming a block of its own:
//! the association between "this call" and "the collection that may happen in
//! it" is what an LLVM statepoint needs, and a separate block loses it.
//!
//! ### What it carries, and why it is a definition
//!
//! The live set: the locals holding traceable references that something *after*
//! this point still reads. It is the root set the collector traces, and it is
//! also the list of relocations, because a moving collector leaves every one of
//! those locals holding a different address (see [`Safepoint`]).
//!
//! Precision is not only a performance question. An over-approximate live set
//! keeps garbage alive, and with a moving collector it also means relocating
//! objects nothing will ever read again (§6). So this is real liveness — a
//! backward dataflow to a fixed point — rather than "every pointer local in the
//! frame".
//!
//! ### The one over-approximation left
//!
//! [`is_root`] asks whether a **type** can contain a reference, and a raw `*T`
//! answers yes whatever `T` is. A vtable pointer is a `*void` by then (§7b) and
//! is counted with the rest. Narrowing that wants a distinction between a
//! managed reference and a machine address which the type system does not draw
//! today; counting a code pointer as a root is safe and costs a word in a stack
//! map, so it waits for the language to have the distinction rather than for
//! this pass to guess at it.

use std::collections::{HashMap, HashSet};

use super::{
    Base, BlockId, Function, Intrinsic, LocalId, Operand, Origin, Place, Rvalue, Safepoint,
    StmtKind, TermKind, Ty, TypeDef, Unit,
};

/// Annotate every safepoint in the program with its live set, and — when
/// `frames` (`-C gc=precise`) — give every function that holds a root across
/// one its shadow-stack frame ([`super::GcFrame`]).
pub fn annotate(unit: &mut Unit, frames: bool) {
    let types = std::mem::take(&mut unit.types);
    let cx = Roots { defined: &types };
    for f in &mut unit.funcs {
        annotate_function(&cx, f);
        if frames && !f.attrs.collector {
            f.attrs.frame = frame(&cx, f);
        }
    }
    unit.types = types;
}

/// The shadow-stack frame `f` needs: every root some safepoint finds live,
/// and every root whose address is taken. `None` when that is nobody.
fn frame(cx: &Roots, f: &Function) -> Option<super::GcFrame> {
    let roots: HashSet<LocalId> = f
        .locals
        .iter()
        .filter(|l| cx.is_root(&l.ty, 0))
        .map(|l| l.id)
        .collect();
    if roots.is_empty() {
        return None;
    }
    let mut memory: HashSet<LocalId> = HashSet::new();
    let mut all: HashSet<LocalId> = HashSet::new();
    for b in &f.blocks {
        for s in &b.stmts {
            if let Some(p) = &s.safepoint {
                all.extend(p.live.iter().copied());
            }
            if let StmtKind::Assign {
                value: Rvalue::Ref(place),
                ..
            } = &s.kind
                && let Base::Local(l) = place.base
                && roots.contains(&l)
                && !place
                    .projection
                    .iter()
                    .any(|p| matches!(p, super::Projection::Deref))
            {
                // `&x`, `&x.f`, `&x[i]`: the slot itself escapes into a
                // value, and whoever holds that value may write the root
                // behind the frame's back. Through a `.*` the address is the
                // pointee's, and the local is only read.
                memory.insert(l);
            }
        }
        // A back edge collects nothing yet (no polls before the collector
        // exists), so its live set is not a frame slot of its own.
    }
    all.extend(memory.iter().copied());
    if all.is_empty() {
        return None;
    }
    let mut roots: Vec<LocalId> = all.into_iter().collect();
    roots.sort_by_key(|l| l.0);
    let mut memory: Vec<LocalId> = memory.into_iter().collect();
    memory.sort_by_key(|l| l.0);
    Some(super::GcFrame { roots, memory })
}

/// What the root question needs: the flattened definitions, which is where a
/// named type's members are (§7b).
pub(super) struct Roots<'a> {
    pub(super) defined: &'a [TypeDef],
}

fn annotate_function(cx: &Roots, f: &mut Function) {
    // Which locals are worth tracing at all. A non-pointer local is never a
    // root (§6), so it never enters the dataflow and never reaches a stack map.
    let roots: HashSet<LocalId> = f
        .locals
        .iter()
        .filter(|l| cx.is_root(&l.ty, 0))
        .map(|l| l.id)
        .collect();
    if roots.is_empty() {
        return;
    }

    let back = back_edges(f);
    let live_out = liveness(f, &roots);

    for b in &mut f.blocks {
        // Walk the block backwards, carrying the set live *after* the point in
        // hand. A safepoint's roots are exactly that set: what the collector
        // must trace is what somebody is still going to read.
        let mut live = live_out.get(&b.id).cloned().unwrap_or_default();
        b.term.safepoint = back.contains(&b.id).then(|| point(&live));
        term_reads(&b.term.kind, &mut live, &roots);
        for s in b.stmts.iter_mut().rev() {
            let is_point = match &s.kind {
                // An allocation and a collection are the two intrinsics that
                // can start one; the rest are instructions, and an instruction
                // does not call the collector.
                StmtKind::Call {
                    callee: super::Callee::Intrinsic(i),
                    ..
                } => matches!(i, Intrinsic::New | Intrinsic::Make | Intrinsic::GcCollect),
                StmtKind::Call { .. } => true,
                StmtKind::Assign { .. } | StmtKind::Drop(_) => false,
            };
            // The set is the one live **before** the statement, not after it.
            // Collection happens while the statement is running — inside the
            // callee, inside the allocator — and at that moment the destination
            // has not been written, so relocating it would relocate whatever the
            // slot happened to hold. What is live going in is exactly the
            // arguments plus everything a later block still reads.
            stmt_effect(&s.kind, &mut live, &roots);
            s.safepoint = is_point.then(|| point(&live));
        }
    }
}

fn point(live: &HashSet<LocalId>) -> Safepoint {
    let mut live: Vec<LocalId> = live.iter().copied().collect();
    // Sorted, because a set has no order and a dump that reorders between runs
    // is a dump nothing can be tested against.
    live.sort_by_key(|l| l.0);
    Safepoint { live }
}

// ===< Liveness >===

/// The set of roots live on the way *out* of each block, to a fixed point.
fn liveness(f: &Function, roots: &HashSet<LocalId>) -> HashMap<BlockId, HashSet<LocalId>> {
    let mut live_in: HashMap<BlockId, HashSet<LocalId>> = HashMap::new();
    let mut out: HashMap<BlockId, HashSet<LocalId>> = HashMap::new();
    let mut changed = true;
    while changed {
        changed = false;
        for b in f.blocks.iter().rev() {
            let mut live = HashSet::new();
            for succ in successors(&b.term.kind) {
                if let Some(s) = live_in.get(&succ) {
                    live.extend(s.iter().copied());
                }
            }
            out.insert(b.id, live.clone());
            term_reads(&b.term.kind, &mut live, roots);
            for s in b.stmts.iter().rev() {
                stmt_effect(&s.kind, &mut live, roots);
            }
            if live_in.get(&b.id) != Some(&live) {
                live_in.insert(b.id, live);
                changed = true;
            }
        }
    }
    out
}

fn successors(t: &TermKind) -> Vec<BlockId> {
    match t {
        TermKind::Goto(b) => vec![*b],
        TermKind::Switch {
            arms, otherwise, ..
        } => arms.iter().map(|(_, b)| *b).chain([*otherwise]).collect(),
        TermKind::Return(_) | TermKind::Unreachable => Vec::new(),
    }
}

/// Apply one statement to the live set, walking backwards: kills first, then
/// the reads it adds back.
fn stmt_effect(k: &StmtKind, live: &mut HashSet<LocalId>, roots: &HashSet<LocalId>) {
    match k {
        StmtKind::Assign { place, value } => {
            write(place, live, roots);
            rvalue_reads(value, live, roots);
        }
        StmtKind::Call { dest, callee, args } => {
            if let Some(d) = dest {
                write(d, live, roots);
            }
            if let super::Callee::Indirect(o) = callee {
                operand_reads(o, live, roots);
            }
            for a in args {
                operand_reads(a, live, roots);
            }
        }
        // A `drop` **reads** the pointer it frees, which is what keeps the
        // allocation traceable right up to the point it stops existing.
        StmtKind::Drop(o) => operand_reads(o, live, roots),
    }
}

/// A write to a *whole* local ends the previous value's live range — and is not
/// a read of it. A write **through** a projection is the other case entirely: it
/// reads the base to find out where to store.
fn write(p: &Place, live: &mut HashSet<LocalId>, roots: &HashSet<LocalId>) {
    match (&p.base, p.projection.is_empty()) {
        (Base::Local(l), true) => {
            live.remove(l);
        }
        _ => place_reads(p, live, roots),
    }
}

fn term_reads(t: &TermKind, live: &mut HashSet<LocalId>, roots: &HashSet<LocalId>) {
    match t {
        TermKind::Switch { value, .. } => operand_reads(value, live, roots),
        TermKind::Return(Some(v)) => operand_reads(v, live, roots),
        TermKind::Goto(_) | TermKind::Return(None) | TermKind::Unreachable => {}
    }
}

fn rvalue_reads(v: &Rvalue, live: &mut HashSet<LocalId>, roots: &HashSet<LocalId>) {
    match v {
        Rvalue::Use(o) => operand_reads(o, live, roots),
        Rvalue::Ref(place) => place_reads(place, live, roots),
        Rvalue::Op { args, .. } => {
            for o in args {
                operand_reads(o, live, roots);
            }
        }
        Rvalue::Cast { value, .. } => operand_reads(value, live, roots),
        Rvalue::Aggregate { fields, .. } => {
            for o in fields {
                operand_reads(o, live, roots);
            }
        }
        Rvalue::Offset { ptr, index, .. } => {
            operand_reads(ptr, live, roots);
            operand_reads(index, live, roots);
        }
    }
}

fn operand_reads(o: &Operand, live: &mut HashSet<LocalId>, roots: &HashSet<LocalId>) {
    if let Operand::Copy(p) = o {
        place_reads(p, live, roots);
    }
}

/// Reading a place reads its base, and reads whatever a `[i]` projection
/// indexes with.
fn place_reads(p: &Place, live: &mut HashSet<LocalId>, roots: &HashSet<LocalId>) {
    if let Base::Local(l) = &p.base
        && roots.contains(l)
    {
        live.insert(*l);
    }
    for proj in &p.projection {
        if let super::Projection::Index(o) = proj {
            operand_reads(o, live, roots);
        }
    }
}

// ===< Back edges >===

/// The blocks whose terminator closes a cycle — a jump to a block already on the
/// current path through the graph.
///
/// A DFS with the path marked is enough and needs no dominator tree: an edge to
/// a block that is still open is a back edge by definition, and that is the same
/// answer dominators give on the reducible graphs this lowering produces.
fn back_edges(f: &Function) -> HashSet<BlockId> {
    let index: HashMap<BlockId, usize> = f
        .blocks
        .iter()
        .enumerate()
        .map(|(i, b)| (b.id, i))
        .collect();
    let mut done = HashSet::new();
    let mut open = HashSet::new();
    let mut found = HashSet::new();
    let mut stack: Vec<(BlockId, usize)> = Vec::new();
    if f.blocks.is_empty() {
        return found;
    }
    stack.push((f.blocks[0].id, 0));
    open.insert(f.blocks[0].id);
    while let Some((id, next)) = stack.pop() {
        let Some(&i) = index.get(&id) else { continue };
        let succs = successors(&f.blocks[i].term.kind);
        if next < succs.len() {
            stack.push((id, next + 1));
            let s = succs[next];
            if open.contains(&s) {
                found.insert(id);
            } else if !done.contains(&s) {
                open.insert(s);
                stack.push((s, 0));
            }
        } else {
            open.remove(&id);
            done.insert(id);
        }
    }
    found
}

// ===< What counts as a root >===

impl Roots<'_> {
    /// Whether a value of this type can hold a reference the collector must know
    /// about.
    ///
    /// It is asked of the *type* rather than of the value, and it looks
    /// **through** aggregates: a struct with a pointer member is as much a root
    /// as the pointer is, because the frame slot holding it is where that
    /// pointer lives. A slice is one for the same reason — it is `{ ptr, len }`
    /// by now (§7b), and the table is what says so.
    pub(super) fn is_root(&self, ty: &Ty, depth: usize) -> bool {
        // A type that reaches this deep has a pointer somewhere above it or is
        // recursive, and a recursive type is recursive *through* a pointer.
        if depth > 8 {
            return true;
        }
        match ty {
            // A pointer to a vtable is a pointer to **code**, and code is not
            // in the heap. It is the one address LIR can tell apart from a
            // managed reference, because the vtable is an ordinary global with
            // a type of its own (§7b).
            Ty::Ptr(inner) => !self.is_vtable(inner),
            // A function pointer is code as well.
            Ty::Func { .. } => false,
            Ty::Array { elem, .. } => self.is_root(elem, depth + 1),
            Ty::Named(id) => self.named_is_root(*id, depth),
            _ => false,
        }
    }

    fn is_vtable(&self, ty: &Ty) -> bool {
        let Ty::Named(id) = ty else { return false };
        matches!(
            self.defined.get(id.0 as usize).map(|t| &t.origin),
            Some(Origin::Vtable { .. })
        )
    }

    /// A named type is a root when one of its members is.
    ///
    /// An **enum** is the case worth naming: its flattened members are a tag and
    /// `[N]u8` of shared payload, which holds no pointer as far as a type can
    /// tell, so the variants' own types are what the question has to be asked
    /// of.
    fn named_is_root(&self, id: super::TypeId, depth: usize) -> bool {
        let Some(t) = self.defined.get(id.0 as usize) else {
            // A type with no definition here would be a defect in the lowering.
            // Answering yes is the safe direction: a root missed is a use after
            // free, and a root invented is a word in a stack map.
            return true;
        };
        if let Origin::Enum { variants } = &t.origin {
            return variants.iter().any(|v| self.named_is_root(v.ty, depth + 1));
        }
        t.members.iter().any(|m| self.is_root(&m.ty, depth + 1))
    }
}
