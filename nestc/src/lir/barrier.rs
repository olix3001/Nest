//! Which stores need the collector's write barrier (`docs/.../internals/gc.md`).
//!
//! A generational collector traces only the young objects at a minor
//! collection, so an old object written to hold a young reference must be
//! recorded: that is the barrier, a card mark the backend emits after the
//! store. This pass decides where it goes; a backend lowers a marked
//! statement to the store followed by `_NEbarrier(slot, bytes)`.
//!
//! ### Which stores
//!
//! A store of a value whose type can hold a reference ([`Roots::is_root`])
//! into a place reached through a `.*`. A place with no `Deref` is a local's
//! frame slot or a static, and both are roots the collector reads in full at
//! every collection, so they need none (§6). Through a `.*` the address may be
//! the heap, the stack (a non-escaping `&x`) or a static; the barrier checks
//! the address at run time, which is cheaper than knowing it here.
//!
//! `memcpy` into a slice whose elements can hold a reference is a store too;
//! `memset` writes a byte pattern, which creates no reference worth
//! remembering, and needs none.
//!
//! ### The one elision
//!
//! A store into an object allocated earlier in the same block, with no
//! safepoint since: it is in the nursery (nothing has collected since it was
//! made) or was allocated already remembered, so the card would say nothing
//! new. That covers the stores that fill a fresh `new` / `make` — the common
//! case. The collector must honour its half: an object allocated outside the
//! nursery (the large-object space) starts with its cards dirty.

use std::collections::HashSet;

use super::safepoint::Roots;
use super::{Base, Callee, Function, Intrinsic, LocalId, Operand, Place, Projection, Rvalue};
use super::{StmtKind, Ty, Unit};

/// Mark every store that needs a barrier. Only under `-C gc=precise`.
pub fn annotate(unit: &mut Unit) {
    let types = std::mem::take(&mut unit.types);
    let globals: Vec<Ty> = unit.globals.iter().map(|g| g.ty.clone()).collect();
    let cx = Cx {
        roots: Roots { defined: &types },
        globals: &globals,
    };
    // The collector's own stores are into memory it manages by hand.
    for f in unit.funcs.iter_mut().filter(|f| !f.attrs.collector) {
        annotate_function(&cx, f);
    }
    unit.types = types;
}

struct Cx<'a> {
    roots: Roots<'a>,
    globals: &'a [Ty],
}

fn annotate_function(cx: &Cx, f: &mut Function) {
    // A local whose address is taken can be rewritten behind the pass's back,
    // so it never counts as holding a fresh object.
    let mut taken: HashSet<LocalId> = HashSet::new();
    for b in &f.blocks {
        for s in &b.stmts {
            if let StmtKind::Assign {
                value: Rvalue::Ref(p),
                ..
            } = &s.kind
                && let Base::Local(l) = p.base
                && !has_deref(p)
            {
                taken.insert(l);
            }
        }
    }
    let locals: Vec<Ty> = f.locals.iter().map(|l| l.ty.clone()).collect();
    for b in &mut f.blocks {
        let mut fresh: HashSet<LocalId> = HashSet::new();
        for s in &mut b.stmts {
            match &s.kind {
                StmtKind::Assign { place, value } => {
                    s.barrier = cx.needs(&locals, place, &fresh);
                    kill(place, &mut fresh);
                    // A copy of a fresh pointer into another local, which is
                    // how `const a := new.<T>()` arrives: through temporaries.
                    if let Base::Local(to) = place.base
                        && place.projection.is_empty()
                        && !taken.contains(&to)
                        && let Rvalue::Use(Operand::Copy(src)) = value
                        && src.projection.is_empty()
                        && let Base::Local(from) = src.base
                        && fresh.contains(&from)
                    {
                        fresh.insert(to);
                    }
                }
                StmtKind::Call { dest, callee, args } => {
                    // The same points `safepoint::annotate` calls safepoints:
                    // a collection may run, and an object made before it may
                    // now be old.
                    let point = match callee {
                        Callee::Intrinsic(i) => {
                            matches!(i, Intrinsic::New | Intrinsic::Make | Intrinsic::GcCollect)
                        }
                        _ => true,
                    };
                    if point {
                        fresh.clear();
                    }
                    let mut barrier = false;
                    if let Some(d) = dest {
                        barrier = cx.needs(&locals, d, &fresh);
                        kill(d, &mut fresh);
                    }
                    match callee {
                        Callee::Intrinsic(Intrinsic::New | Intrinsic::Make) => {
                            if let Some(d) = dest
                                && let Base::Local(l) = d.base
                                && d.projection.is_empty()
                                && !taken.contains(&l)
                            {
                                fresh.insert(l);
                            }
                        }
                        Callee::Intrinsic(Intrinsic::Memcpy) => {
                            if let Some(Operand::Copy(p)) = args.first()
                                && let Some(Ty::Ptr(elem)) = cx.ty(&locals, p)
                            {
                                barrier = cx.roots.is_root(&elem, 0);
                            }
                        }
                        _ => {}
                    }
                    s.barrier = barrier;
                }
                StmtKind::Drop(_) => {}
            }
        }
    }
}

impl Cx<'_> {
    fn ty(&self, locals: &[Ty], p: &Place) -> Option<Ty> {
        let base = match p.base {
            Base::Local(l) => locals.get(l.0 as usize)?,
            Base::Global(g) => self.globals.get(g.0 as usize)?,
        };
        super::gc_desc::place_ty(self.roots.defined, base, p)
    }

    /// Whether a store into `place` needs a barrier.
    fn needs(&self, locals: &[Ty], place: &Place, fresh: &HashSet<LocalId>) -> bool {
        if !has_deref(place) || is_fresh(place, fresh) {
            return false;
        }
        // A place whose type cannot be worked out is a defect in the lowering;
        // a barrier too many is the safe direction.
        self.ty(locals, place)
            .is_none_or(|t| self.roots.is_root(&t, 0))
    }
}

fn has_deref(p: &Place) -> bool {
    p.projection.iter().any(|p| matches!(p, Projection::Deref))
}

/// A place inside an object a fresh local points at: `x.*…`, or `x.ptr.*…`
/// for a slice from `make`. Exactly one `.*`, with only member reads before
/// it — a second one has left the fresh object for whatever it points at.
fn is_fresh(p: &Place, fresh: &HashSet<LocalId>) -> bool {
    let Base::Local(l) = p.base else { return false };
    if !fresh.contains(&l) {
        return false;
    }
    let Some(first) = p
        .projection
        .iter()
        .position(|p| matches!(p, Projection::Deref))
    else {
        return false;
    };
    p.projection[..first]
        .iter()
        .all(|p| matches!(p, Projection::Field { .. }))
        && !p.projection[first + 1..]
            .iter()
            .any(|p| matches!(p, Projection::Deref))
}

/// Writing a local itself ends whatever it held being fresh.
fn kill(p: &Place, fresh: &mut HashSet<LocalId>) {
    if let Base::Local(l) = p.base
        && !has_deref(p)
    {
        fresh.remove(&l);
    }
}
