//! Monomorphization: turning a generic program into a concrete one.
//!
//! A generic function is not code. `func <T> (x: T) -> T` describes a *family*
//! of functions, one per `T` any call site chooses, and a machine can be handed
//! only a member of that family — the parameter has to have a size before
//! anything can be pushed onto a stack for it. This pass is where the family
//! becomes its members: it walks the call graph from the program's entry points,
//! records every distinct set of generic arguments a function is reached with,
//! and emits one concrete [`Function`] per set.
//!
//! # What it decides, and why it is the one that decides it
//!
//! Three things happen here that nothing else can do:
//!
//! 1. **Identity.** "The `push` for `Vec.<i32>`" is a different function from
//!    "the `push` for `Vec.<f64>`", and this is where they become two
//!    [`DefId`]s. Every later stage can then talk about a function without also
//!    carrying the arguments it was instantiated with.
//! 2. **Names.** Because identity is decided here, the *symbol* is too
//!    (`design/lir.md` §7). A mangled name has one job — be injective — and it
//!    is the encoding of the instantiation key, so computing it anywhere else
//!    would mean deriving the key a second time, from a second implementation
//!    free to disagree. A disagreement between the two is a duplicate symbol or
//!    a missing one.
//! 3. **Dispatch through a bound.** `t.total()` on a `<T: Summing>` is an
//!    [`Dispatch::Generic`] call: the trait is known, the impl is not, because
//!    which impl applies is a question about `T`, and `T` is not a type yet.
//!    Once it is, the question has an answer, and answering it is the last thing
//!    standing between the IR and a program whose every call has a callee.
//!
//! # Where the arguments come from
//!
//! Not from here. Inference already worked out what each call site instantiated
//! its callee with — that *is* what inferring a call is — and it recorded the
//! answer as an [`Instantiation`] on the call, against the callee's
//! [`Generics`]. This pass reads the pair back.
//!
//! The alternative would be to unify the callee's declared signature against the
//! type the call settled on and recover the arguments from the result. That is a
//! second implementation of something already computed once, and it is wrong
//! wherever the signature does not mention a parameter — `func <T> () -> usize {
//! return $size_of.<T>() }` has no `T` anywhere in `func() -> usize`.
//!
//! # What the walk is for
//!
//! Not dead-code elimination. Whether to drop a function nothing calls is a
//! decision about the artifact being built — a library keeps its public surface
//! where an executable does not — and it is not this pass's to make. Every
//! concrete function is emitted and every one gets a symbol.
//!
//! What the walk decides is narrower, and is the thing that genuinely cannot be
//! decided any other way: **which instantiations exist**. There is no list of
//! them to enumerate; `Vec.<i32>` exists because something asked for it.
//!
//! That is also why the roots are every concrete function rather than `main`
//! (see [`roots`]): since nothing is dropped, everything emitted must have the
//! callees it names, and a generic declaration does not survive this pass.

use std::collections::{HashMap, HashSet, VecDeque};

use crate::common::diagnostic::Diagnostic;
use crate::common::source::FileId;
use crate::common::symbol::Symbol;
use crate::parser::ast::Lit;
use crate::sema::def::{DefId, DefKind, DefTable};
use crate::sema::impls::ImplTable;
use crate::sema::infer::{GenericArg, Generics, ImplTarget, Instantiation, RangeReported};
use crate::sema::ty::{Const, ConstArg, FloatWidth, MemberStep, Ty};

use super::const_eval::ConstValue;
use super::{
    Arm, Binding, Block, ComptimeBranch, ComptimeLoop, DeferredBounds, Dispatch, Expr, ExprKind,
    Function, ImplicitCast, IrId, Linked, MemberCall, MemberField, MemberPick, Meta, Pattern,
    PatternKind, VisitorMut, walk_block_mut, walk_expr_mut, walk_function_mut, walk_pattern_mut,
    walk_stmt_mut,
};

/// What one [`Function`] in the monomorphized program *is*: an instantiation of
/// a declaration, and the two names it will be known by.
///
/// Stamped on the function's [`IrId`] rather than held as a field for the reason
/// every other cross-shape fact is metadata (see [`super::meta`]): it is
/// computed by this pass and read by the ones after it, and putting it in
/// [`Function`] would mean every earlier stage constructing a value it has no
/// answer for.
#[derive(Debug, Clone)]
pub struct Instance {
    /// The declaration this instantiates. Equal to the function's own `def` when
    /// nothing was instantiated — a concrete function is its own only instance,
    /// and saying so uniformly is what lets a consumer read this on *every*
    /// function instead of asking first whether there is one.
    pub origin: DefId,
    /// What each of the declaration's [`Generics`] was bound to, in that order.
    /// Empty for a concrete function.
    pub args: Vec<GenericArg>,
    /// The unmangled name, with the arguments written out
    /// (`core.Vec.push.<i32>`). For dumps, diagnostics and profiles; dropped at
    /// codegen.
    pub name: String,
    /// The name the linker sees. **This** is what the program is keyed by from
    /// here on (`design/lir.md` §7).
    pub symbol: Symbol,
}

/// Which function fills each slot of one vtable, stamped on the
/// `*T` → `*dyn Trait` coercion that asked for it.
///
/// One coercion, one vtable: the pair `(trait, concrete)` is what a vtable *is*,
/// and the coercion node is the only place in the program where both are written
/// down together. Two coercions to the same pair record the same answer, and the
/// LIR lowering keys its table on the pair so only one constant is emitted
/// (`design/lir.md` §7b).
///
/// A `None` slot is one no impl and no default body fills, which object safety
/// should have made impossible. It is recorded as a hole rather than filled with
/// a guess, so that a defect shows up as a hole rather than as a call to the
/// wrong function.
/// One vtable per member of the type a `member_dyn` intrinsic was
/// instantiated at, in declaration order — the table `Member.index` selects
/// from. A `None` entry is a member whose type has no impl of the trait,
/// already reported.
#[derive(Debug, Clone)]
pub struct MemberVtables(pub Vec<Option<VtableSlots>>);

#[derive(Debug, Clone)]
pub struct VtableSlots {
    pub trait_def: DefId,
    pub concrete: Ty,
    /// One entry per trait method, in the trait's declaration order.
    pub slots: Vec<Option<DefId>>,
    /// The object type, `dyn Trait.<args>`, when the coercion said. A `Func`
    /// vtable's one slot has the signature its arguments state, so it is the
    /// object type, not the trait, that says what the table looks like.
    pub object: Option<Ty>,
}

/// Monomorphize `linked` in place: instantiate every generic function reached
/// from the program's entry points, resolve every call through a bound, and give
/// every function a symbol.
///
/// `defs` is taken mutably because an instantiation is a **new definition**: it
/// has a name no source wrote and needs a [`DefId`] of its own, since that is
/// what [`Linked`] is keyed by.
///
/// `asked` is the instantiations the **compiler** wants rather than the program:
/// a `Result`-returning `@test` needs `#lang("test_result")` at its own error
/// type, and nothing in the source names it. They are reached alongside the
/// roots, so their bodies are walked like any other, and the def each one was
/// given comes back in the same order.
#[allow(clippy::too_many_arguments)]
pub fn run(
    defs: &mut DefTable,
    decls: &crate::sema::decl::DeclTable,
    meta: &Meta,
    linked: &mut Linked,
    impls: &ImplTable,
    targets: &[ImplTarget],
    compiled_elsewhere: &dyn Fn(DefId) -> bool,
    asked: &[(DefId, Vec<GenericArg>)],
    target: crate::common::options::Target,
) -> (Vec<Diagnostic>, Vec<DefId>) {
    let externs: HashMap<DefId, Symbol> = linked
        .funcs()
        .filter(|f| f.extern_abi.is_some() || f.body.is_none())
        .map(|f| (f.def, fixed_symbol(defs, f)))
        .collect();
    let mut mono = Mono {
        defs,
        decls,
        meta,
        impls,
        targets,
        target,
        out: Vec::new(),
        externs,
        queue: VecDeque::new(),
        emitted: HashMap::new(),
        done: HashSet::new(),
        too_deep: HashSet::new(),
        member_impl: impls
            .impls
            .iter()
            .enumerate()
            .filter(|(_, imp)| imp.trait_def.is_some())
            .flat_map(|(i, imp)| imp.members.values().map(move |&m| (m, i)))
            .collect(),
        impl_ns: HashMap::new(),
        lang: HashMap::new(),
        per_copy: HashSet::new(),
        current: None,
        passed_traits: Vec::new(),
        fix: false,
    };
    mono.lang = mono
        .defs
        .iter()
        .enumerate()
        .filter_map(|(i, d)| Some((d.lang.as_ref()?.to_string(), DefId(i as u32))))
        .collect();
    for (i, imp) in impls.impls.iter().enumerate() {
        for &m in imp.members.values() {
            if let Some(ns) = mono.defs.get(m).parent
                && mono.defs.get(ns).name.as_str().starts_with('<')
            {
                mono.impl_ns.insert(ns, i);
            }
        }
    }

    // A function a library defines was compiled with the library, and so was
    // everything it instantiates: it is declared here, not emitted, so it asks
    // for nothing. It is still named — the declaration needs its symbol — and
    // marked done, so a call to it from here does not walk its body either.
    for root in roots(mono.defs, mono.meta, linked) {
        if compiled_elsewhere(root) {
            if mono.done.insert(root)
                && let Some(f) = linked.get(root)
            {
                let id = f.id;
                let qual = mono.trait_qualifier(linked, root, &[]);
                mono.stamp(id, root, Vec::new(), 0, qual.as_ref());
            }
            continue;
        }
        mono.reach(linked, root, Vec::new(), 0);
    }
    let asked: Vec<DefId> = asked
        .iter()
        .map(|(def, args)| mono.reach(linked, *def, args.clone(), 0))
        .collect();
    while let Some(job) = mono.queue.pop_front() {
        let Some(original) = linked.get(job.origin).cloned() else {
            continue;
        };
        let mut func = if job.args.is_empty() {
            original
        } else {
            mono.instantiate(linked, &original, job.def, &job.args)
        };
        // Before the walk: a branch this instantiation does not take calls
        // nothing, and may call what does not exist at these arguments.
        mono.decide_comptime(linked, &mut func);
        mono.rewrite(linked, &mut func, job.depth);
        let file = linked.file_of(job.origin).unwrap_or(FileId(0));
        linked.insert(file, func);
    }

    // A generic declaration is not code, and now that its instantiations exist
    // there is nothing it could be emitted as. Dropping it is also what makes
    // the promise checkable: **no `Dispatch::Generic` survives**, and the only
    // place one could still be hiding is the body of a function that was never
    // going to be compiled.
    // A trait's default body is the same: generic over `Self`, and emitted
    // only as the instantiations that bind it.
    let instances: HashSet<DefId> = mono.emitted.values().copied().collect();
    let generic: Vec<DefId> = linked
        .defs()
        .filter(|&d| {
            !mono.generics_of(linked, d).is_empty()
                || (mono.default_body_of(d).is_some() && !instances.contains(&d))
        })
        .collect();
    for def in generic {
        linked.remove(def);
    }

    (mono.out, asked)
}

/// The functions the walk starts from: **every concrete function the
/// compilation declares**.
///
/// That is wider than "the program's entry points", and deliberately so. This
/// pass does not drop what nothing calls — whether to is a decision about the
/// artifact being built, not about types, and a library keeps its public surface
/// where an executable does not. But a function that *is* emitted must have
/// everything it calls, and a generic declaration does not survive this pass: if
/// an unreached `f` calls `len.<[]u8>` and the walk never visited `f`, `f` would
/// be left naming a function that no longer exists.
///
/// So the rule is the one that follows from not eliminating anything: every
/// function that will be emitted is a root. When dead-code elimination arrives
/// the set narrows by itself, to `main` and the `extern` symbols the outside
/// world can call — the walk here does not change, only what is kept.
///
/// A **generic** declaration is not a root. There is no instantiation of it to
/// emit, and which ones exist is a question about its callers — for a `@public`
/// generic in a library, about a consumer this compilation cannot see. Cross
/// compilation-unit generics are a separate problem and this is the shape of it.
fn roots(defs: &DefTable, meta: &Meta, linked: &Linked) -> Vec<DefId> {
    linked
        .funcs()
        .filter(|f| {
            meta.get::<Generics>(f.id)
                .is_none_or(|g| g.params.is_empty())
        })
        // A trait's default body is generic over `Self` without saying so, and
        // is instantiated once per type that takes it.
        .filter(|f| {
            defs.get(f.def)
                .parent
                .is_none_or(|p| defs.get(p).kind != DefKind::Trait)
        })
        .map(|f| f.def)
        .collect()
}

// ===< The driver >===

/// One instantiation waiting to be emitted.
struct Job {
    /// The declaration being instantiated.
    origin: DefId,
    /// The def the instantiation will be known by — a fresh one when there are
    /// arguments, `origin` itself when there are none.
    def: DefId,
    args: Vec<GenericArg>,
    /// How many instantiations deep this one is: a root is 0, and a callee is
    /// one more than the body it was found in. See [`INSTANTIATION_DEPTH`].
    depth: u32,
}

/// How many instantiations deep the walk may go before giving up.
///
/// A generic function that calls itself at a *bigger* type has no fixed point:
/// `grow.<T>` calling `grow.<Box.<T>>` asks for `Box.<Box.<T>>` next, and there
/// is no argument set at which it stops. The program is legal to write and there
/// is no finite program to emit for it, so the compiler has to say so rather
/// than run until it dies — which, without this, it does: the types grow with
/// the queue and the first thing to break is the stack, under the recursion in
/// `subst_ty` or in mangling.
///
/// Plain recursion at the *same* arguments is not affected and needs no budget:
/// the instantiation is already queued when its own body is walked, so it is
/// found in `emitted` and the walk stops there.
///
/// 64 is deep enough that no honest program reaches it — a type nested 64 deep
/// is not something anyone writes — and shallow enough to fail in well under a
/// second.
const INSTANTIATION_DEPTH: u32 = 64;

struct Mono<'a> {
    defs: &'a mut DefTable,
    /// What inference recorded about each declaration — here, what a pinned
    /// associated-type parameter stands for ([`Mono::complete_impl_bindings`]).
    decls: &'a crate::sema::decl::DeclTable,
    meta: &'a Meta,
    impls: &'a ImplTable,
    targets: &'a [ImplTarget],
    /// For the layouts a `comptime if` condition may ask about.
    target: crate::common::options::Target,
    out: Vec<Diagnostic>,
    /// Every function declared with no body, and the symbol it links to: an
    /// `extern("c")` one's bare name — that is what C expects — and a `#lang`
    /// hook's slot (`_NElang_<tag>`). Mangling has to know, and the
    /// [`Function`] is not always in hand where a symbol is computed.
    externs: HashMap<DefId, Symbol>,
    queue: VecDeque<Job>,
    /// Instantiation key → the def emitted for it. The key is the **symbol**,
    /// which is exactly the right thing to deduplicate on: a mangled name's one
    /// job is to be injective, so two argument sets share a symbol precisely
    /// when they are the same instantiation (`design/lir.md` §7). Keying on the
    /// arguments themselves would need a `Hash` on [`Ty`], which it does not
    /// have — a `const` argument may hold a float.
    emitted: HashMap<Symbol, DefId>,
    /// Every def already queued or emitted, so a recursive generic function
    /// (`fact.<T>` calling itself) terminates.
    done: HashSet<DefId>,
    /// Declarations already reported as having no finite set of instantiations,
    /// so one runaway generic produces one diagnostic.
    too_deep: HashSet<DefId>,
    /// Which `impl` each member was declared in.
    ///
    /// Only a **trait** impl's members are here, and only because of naming: two
    /// impls of one trait-with-arguments for one type — `impl Conv.<i32> for
    /// Vec3` beside `impl Conv.<bool> for Vec3` — are coherent (§4.9), declare
    /// the same member name, and share a canonical path. Without the trait in
    /// the symbol they would share a symbol too, which is the one thing a
    /// mangled name may not do.
    member_impl: HashMap<DefId, usize>,
    /// The anonymous namespace each structural `impl` parks its members in
    /// (`<impl []T>`), mapped to that impl. The namespace's name is a label for
    /// a dump, and not something a symbol may contain, so a member's symbol
    /// encodes the impl's self type in its place.
    impl_ns: HashMap<DefId, usize>,
    /// Every `#lang` item by its tag: the operator traits a primitive-looking
    /// operator dispatches through once its operands turn out not to be
    /// primitives (see [`Mono::lower_operator`]).
    lang: HashMap<String, DefId>,
    /// The calls through a trait that a copy of a `comptime for` over members
    /// made of a call on `v.[m]`: inference assumed the member implements the
    /// trait, so a missing impl is the program's mistake, not this pass's.
    per_copy: HashSet<IrId>,
    /// The instantiation being rewritten, which a diagnostic about one of its
    /// operators names.
    current: Option<String>,
    /// The traits the instantiation being checked was passed for its
    /// `<trait Tr>` parameters: a method name more than one trait of the
    /// receiver declares is the one of these traits, as its bound says.
    passed_traits: Vec<DefId>,
    /// Whether the instantiation [`Mono::instantiate`] just made reaches
    /// through a value known only per copy (a field or a method of a `v: T`
    /// in a type dependent `comptime` body), which [`Fixer`] resolves once
    /// its `comptime` forms are decided.
    fix: bool,
}

impl Mono<'_> {
    /// The traits `args` pass for `<trait Tr>` parameters: a function's as
    /// [`GenericArg::Trait`], a type's (as an impl method's instantiation
    /// carries them) as the trait's own nominal type.
    fn traits_passed(&self, args: &[GenericArg]) -> Vec<DefId> {
        args.iter()
            .filter_map(|a| match a {
                GenericArg::Trait(t) => Some(*t),
                GenericArg::Ty(Ty::Nominal { def, args })
                    if args.is_empty() && self.defs.get(*def).kind == DefKind::Trait =>
                {
                    Some(*def)
                }
                _ => None,
            })
            .collect()
    }

    /// What `def` is generic over, or an empty list when it is concrete or
    /// inference never reached it.
    fn generics_of(&self, linked: &Linked, def: DefId) -> Vec<DefId> {
        linked
            .get(def)
            .and_then(|f| self.meta.get::<Generics>(f.id))
            .map(|g| g.params)
            .unwrap_or_default()
    }

    /// The trait a method implements, with its arguments, or `None` for a free
    /// function and for an inherent impl's method.
    ///
    /// This is what keeps two impls apart in a name. `impl Conv.<i32> for Vec3`
    /// and `impl Conv.<bool> for Vec3` both declare `to`, both park it under
    /// `Vec3`, and neither takes a generic argument of its own — so the
    /// canonical path is the same for both and the symbol would be too.
    ///
    /// The impl's *own* generics are substituted out of the arguments first: for
    /// `impl <T> Conv.<T> for Wrap.<T>` instantiated at `i32`, the qualifier is
    /// `Conv.<i32>` and not `Conv.<T>`, because two instantiations of one impl
    /// are two functions and have to be named as such.
    fn trait_qualifier(&self, linked: &Linked, origin: DefId, args: &[GenericArg]) -> Option<Ty> {
        let i = *self.member_impl.get(&origin)?;
        let trait_def = self.impls.impls[i].trait_def?;
        let trait_args = self.targets.get(i).map(|t| t.trait_args.clone())?;

        // The impl's generics are the tail of the instantiation's arguments (see
        // [`Generics::own`]), and they are what the impl's trait arguments are
        // written in terms of.
        let params = self.generics_of(linked, origin);
        let own = self.own_count(linked, origin).min(params.len());
        let mut subst = Subst::default();
        for (p, a) in params[own..].iter().zip(args.iter().skip(own)) {
            match a {
                GenericArg::Ty(t) => {
                    subst.tys.insert(*p, t.clone());
                }
                GenericArg::Const(k) => {
                    subst.consts.insert(*p, k.clone());
                }
                GenericArg::Trait(t) => {
                    subst.traits.insert(*p, *t);
                }
            }
        }
        Some(Ty::Nominal {
            def: trait_def,
            args: trait_args.iter().map(|t| subst_ty(&subst, t)).collect(),
        })
    }

    /// The self type of the anonymous `impl` namespace `def` is declared in, if
    /// it is declared in one.
    fn impl_self(&self, def: DefId) -> Option<&Ty> {
        let ns = self.defs.get(def).parent?;
        let &i = self.impl_ns.get(&ns)?;
        self.targets.get(i).map(|t| &t.self_ty)
    }

    /// How many of `def`'s generic parameters it declared itself (the rest being
    /// the enclosing impl's) — see [`Generics::own`].
    fn own_count(&self, linked: &Linked, def: DefId) -> usize {
        linked
            .get(def)
            .and_then(|f| self.meta.get::<Generics>(f.id))
            .map(|g| g.own)
            .unwrap_or(0)
    }

    /// Note that `origin` is reached with `args`, queueing it if this is the
    /// first time, and return the def its instantiation will have.
    fn reach(
        &mut self,
        linked: &Linked,
        origin: DefId,
        args: Vec<GenericArg>,
        depth: u32,
    ) -> DefId {
        // A bodyless declaration — an `extern("c") func` — is a symbol and a
        // signature and nothing else. It is reached, not instantiated.
        if args.is_empty() {
            if !self.done.insert(origin) {
                return origin;
            }
            if let Some(f) = linked.get(origin) {
                let id = f.id;
                let qual = self.trait_qualifier(linked, origin, &[]);
                self.stamp(id, origin, Vec::new(), 0, qual.as_ref());
            }
            self.queue.push_back(Job {
                origin,
                def: origin,
                args,
                depth,
            });
            return origin;
        }

        if depth >= INSTANTIATION_DEPTH {
            self.report_too_deep(linked, origin);
            return origin;
        }

        let own = self.own_count(linked, origin);
        let qual = self.trait_qualifier(linked, origin, &args);
        let symbol = mangle(
            self.defs,
            &self.externs,
            origin,
            &args,
            own,
            qual.as_ref(),
            self.impl_self(origin),
        );
        if let Some(&d) = self.emitted.get(&symbol) {
            return d;
        }
        // An instantiation is a definition the source never wrote. It keeps the
        // declaration's canonical path — a diagnostic about it should name the
        // function the programmer can see — and carries what makes it *this* one
        // in its [`Instance`].
        let d = self.defs.get(origin);
        let (name, vis, parent, file, span, node, canonical) = (
            d.name.clone(),
            d.vis,
            d.parent,
            d.file,
            d.span,
            d.node,
            d.canonical.clone(),
        );
        let def = self.defs.alloc(
            name,
            DefKind::Func,
            vis,
            parent,
            file,
            span,
            node,
            canonical,
        );
        self.defs.get_mut(def).directives = self.defs.get(origin).directives.clone();
        self.emitted.insert(symbol, def);
        self.done.insert(def);
        self.queue.push_back(Job {
            origin,
            def,
            args,
            depth,
        });
        def
    }

    /// Report a generic that has no finite set of instantiations, once per
    /// declaration.
    ///
    /// Once, because the walk is a breadth-first queue: every sibling of the
    /// call that ran out of depth is about to run out too, and one mistake
    /// should not print sixty times.
    fn report_too_deep(&mut self, linked: &Linked, origin: DefId) {
        if !self.too_deep.insert(origin) {
            return;
        }
        let name = self.defs.canonical_string(origin);
        let mut d = Diagnostic::error(format!(
            "`{name}` has no finite set of instantiations: it was still being instantiated \
             {INSTANTIATION_DEPTH} levels deep"
        ));
        if let Some(span) = linked.get(origin).and_then(|f| self.meta.span(f.id)) {
            d = d.with_primary(span, "this function instantiates itself at a larger type");
        }
        self.out.push(
            d.with_note(
                "a generic that calls itself at a *different* argument — `f.<T>` calling \
             `f.<Box.<T>>` — asks for a new function every time, so there is no finite \
             program to emit"
                    .to_string(),
            ),
        );
    }

    /// Record what a function is, and the two names it will be known by.
    fn stamp(
        &mut self,
        id: IrId,
        origin: DefId,
        args: Vec<GenericArg>,
        own: usize,
        qual: Option<&Ty>,
    ) {
        let symbol = mangle(
            self.defs,
            &self.externs,
            origin,
            &args,
            own,
            qual,
            self.impl_self(origin),
        );
        let name = display_name(self.defs, origin, &args, own, qual);
        self.meta.set(
            id,
            Instance {
                origin,
                args,
                name,
                symbol,
            },
        );
    }

    // ===< Emitting one instantiation >===

    /// Clone `original`'s body into a concrete function, with every occurrence of
    /// its generic parameters replaced by `args`.
    ///
    /// The clone is a **renumbering**: every node gets a fresh [`IrId`] and the
    /// facts hung off the old one are copied across with their types
    /// substituted. It cannot share ids with the declaration, because the one
    /// fact that differs between two instantiations is precisely the per-node
    /// type, and that is keyed by id.
    ///
    /// What is deliberately *not* renumbered is a **local's [`DefId`]**. Two
    /// instantiations of a function share one declaration for each of its
    /// locals, which is what a local's def is: the place it was written. Their
    /// *types* differ and live on the fresh ids above; nothing else about a
    /// local does.
    fn instantiate(
        &mut self,
        linked: &Linked,
        original: &Function,
        def: DefId,
        args: &[GenericArg],
    ) -> Function {
        let params = self
            .meta
            .get::<Generics>(original.id)
            .map(|g| g.params)
            .unwrap_or_default();
        let mut subst = Subst::default();
        for (p, a) in params.iter().zip(args) {
            match a {
                GenericArg::Ty(t) => {
                    subst.tys.insert(*p, t.clone());
                }
                GenericArg::Const(k) => {
                    subst.consts.insert(*p, k.clone());
                }
                GenericArg::Trait(t) => {
                    subst.traits.insert(*p, *t);
                }
            }
        }
        // A default body's `Self` is the argument past its declared ones, and
        // the trait's associated items are placeholders for whatever the impl
        // at that `Self` chose. Both are resolved here, together, because here
        // is where the body and a concrete `Self` first meet.
        let mut assoc: HashMap<DefId, DefId> = HashMap::new();
        if let (Some(trait_def), Some(GenericArg::Ty(t))) =
            (self.default_body_of(original.def), args.get(params.len()))
        {
            subst.tys.insert(trait_def, t.clone());
            self.bind_assoc_items(linked, trait_def, t, &mut subst, &mut assoc);
        }
        // The same question, asked of a **bounded generic parameter** rather
        // than of a default body's `Self`. `impl <T: Float> Display for T`
        // writes `Self.BITS`, which is `T.BITS`, which is the *trait's*
        // declaration: it holds no value, and a body left pointing at it reads
        // whatever happens to be at that symbol. The bound is the promise that
        // an impl supplies one, and the argument here is what it supplies it
        // for, so this is the first point at which the two meet — exactly as
        // above.
        //
        // A declaration already bound is left alone: two parameters sharing a
        // bound would each answer, and the first is the one `Self` came from.
        for (p, a) in params.iter().zip(args) {
            let GenericArg::Ty(t) = a else { continue };
            let Some(bounds) = self.defs.get(*p).param_bounds.clone() else {
                continue;
            };
            for trait_def in bounds {
                self.bind_assoc_items(linked, trait_def, t, &mut subst, &mut assoc);
            }
        }

        // What a type dependent `comptime` body reached from a value of a
        // generic parameter's type — `v.x`, `v.len()` on a `v: T` — now that
        // `T` is concrete (see [`Ty::Deferred`]). A step this instantiation's
        // type does not have is reported where it is taken, if its branch
        // survives (see `Fixer`); its type is an error until then.
        self.passed_traits = self.traits_passed(args);
        let mut roots = Vec::new();
        super::Visitor::visit_function(
            &mut MemberBases {
                meta: self.meta,
                param: None,
                out: &mut roots,
            },
            original,
        );
        if !roots.is_empty() {
            let layouts = super::layout::Layouts::new(self.defs, self.meta, linked, self.target);
            for (base, path) in roots {
                if path.is_empty() {
                    continue;
                }
                let concrete = subst_ty(&subst, &base);
                let path = subst_path(&subst, &path);
                let reached = walk_steps(linked, &layouts, &*self, concrete.clone(), &path)
                    .unwrap_or(Ty::Error);
                subst.members.push((None, concrete, path, reached));
            }
            self.fix = true;
        }

        let mut func = original.clone();
        func.def = def;
        let own = self
            .meta
            .get::<Generics>(original.id)
            .map(|g| g.own)
            .unwrap_or(0);
        let mut cloner = Cloner {
            meta: self.meta,
            subst: &subst,
            assoc,
            picked: Vec::new(),
        };
        cloner.visit_function(&mut func);
        self.per_copy.extend(cloner.picked);
        let qual = self.trait_qualifier(linked, original.def, args);
        self.stamp(func.id, original.def, args.to_vec(), own, qual.as_ref());
        func
    }

    // ===< `comptime if` / `match` / `for` decided per instantiation >===

    /// Keep, of every [`ComptimeBranch`] in `func`, the one branch its condition
    /// chooses now that every type in it is concrete, and unroll every
    /// [`ComptimeLoop`] over the values its sequence has now.
    ///
    /// `func` is already an instantiation — [`Cloner`] substituted its types,
    /// its calls' generic arguments, and each `const` parameter's literal — so
    /// the condition is evaluated as written, by the same evaluator that folds
    /// every other constant: `size_of.<T>()` reads the layout of what `T` became
    /// and a `#const` call runs.
    fn decide_comptime(&mut self, linked: &Linked, func: &mut Function) {
        // The instantiation a diagnostic about one of its copies names.
        let instance = self.meta.get::<Instance>(func.id);
        self.current = instance
            .as_ref()
            .filter(|i| !i.args.is_empty())
            .map(|i| i.name.to_string());
        self.passed_traits = instance
            .map(|i| self.traits_passed(&i.args))
            .unwrap_or_default();
        // The decider looks methods and impls up through `self` while it
        // reports into these, so they are lent to it apart.
        let mut out = std::mem::take(&mut self.out);
        let mut per_copy = std::mem::take(&mut self.per_copy);
        let fixes = std::mem::take(&mut self.fix);
        {
            let layouts = super::layout::Layouts::new(self.defs, self.meta, linked, self.target);
            let mut decider = Decider {
                meta: self.meta,
                defs: self.defs,
                linked,
                layouts: &layouts,
                eval: super::const_eval::ConstEval::new(self.defs, self.meta, linked, &layouts),
                out: &mut out,
                per_copy: &mut per_copy,
                lookup: &*self,
                current: self.current.clone(),
                fixes,
            };
            decider.visit_function(func);
            // Only now, with every `comptime if`/`match` decided, so a copy's
            // dead branch is not held to what its member does not have.
            if decider.fixes {
                let mut fixer = Fixer {
                    decider: &mut decider,
                };
                fixer.visit_function(func);
            }
        }
        self.out = out;
        self.per_copy = per_copy;
    }

    // ===< Walking a concrete function >===

    /// Walk an already-concrete function: resolve each call through a bound into
    /// a direct one, and queue every callee it reaches.
    fn rewrite(&mut self, linked: &Linked, func: &mut Function, depth: u32) {
        self.current = self
            .meta
            .get::<Instance>(func.id)
            .filter(|i| !i.args.is_empty())
            .map(|i| i.name.to_string());
        let mut r = Rewriter {
            mono: self,
            linked,
            depth,
        };
        r.visit_function(func);
    }

    /// Resolve one call and queue what it reaches.
    fn rewrite_call(&mut self, linked: &Linked, e: &mut Expr, depth: u32) {
        let recorded: Option<Vec<GenericArg>> = self.meta.get::<Instantiation>(e.id).map(|i| i.0);
        let callee_ty = self.meta.ty(call_callee_id(e).unwrap_or(e.id));
        let call_id = e.id;
        let ExprKind::Call {
            callee,
            args: call_args_exprs,
            builtin,
            dispatch,
        } = &mut e.kind
        else {
            return;
        };
        // A builtin operator *is* a machine instruction. There is no function on
        // the other end of it, so there is nothing to instantiate and nothing to
        // name — the same O(1) escape every other pass over calls takes.
        if builtin.is_some() {
            return;
        }
        match dispatch {
            // Which function a vtable slot holds is a property of the vtable,
            // not of the call: it stays as it is, and the impls that fill the
            // slots are reached through the `*dyn` coercion that built them.
            Dispatch::Virtual { .. } => {}
            // A call on a `Func` value, now that its type is known (§5.5). A
            // function pointer is called through, which is what a static
            // dispatch on a callee that is not a `Global` already is.
            Dispatch::Func { self_ty } => match self_ty.clone() {
                Ty::Func { .. } => *dispatch = Dispatch::Static,
                // Through a vtable, which the LIR lowering reads the slot of.
                Ty::Ptr { inner, .. } if matches!(*inner, Ty::Dyn { .. }) => {}
                // A closure's call is its own body, lifted into `call`, with the
                // closure handed over first — by address, the way a method takes
                // `self` (§5.5).
                Ty::Nominal { def, args }
                    if self.defs.get(def).kind == crate::sema::def::DefKind::Closure =>
                {
                    let Some(&call) = self.defs.get(def).ns.members.get(&Symbol::new("call"))
                    else {
                        self.report_unresolved_func(call_id, &Ty::Nominal { def, args });
                        return;
                    };
                    let targs: Vec<GenericArg> = args.into_iter().map(GenericArg::Ty).collect();
                    let target = self.reach(linked, call, targs, depth);
                    let closure_ty = self.meta.ty(callee.id).unwrap_or(Ty::Error);
                    let recv_ty = Ty::Ptr {
                        mutable: false,
                        inner: Box::new(closure_ty),
                    };
                    let mut params = vec![recv_ty.clone()];
                    // `f.call(t)` passes the tuple, and the closure's `call`
                    // takes what is in it.
                    if self.meta.has::<crate::ir::SpreadArgs>(call_id) {
                        if let Some(Ty::Tuple(elems)) =
                            call_args_exprs.first().map(|a| self.meta.ty_or_error(a.id))
                        {
                            params.extend(elems);
                        }
                    } else {
                        params.extend(call_args_exprs.iter().map(|a| self.meta.ty_or_error(a.id)));
                    }
                    let fn_ty = Ty::Func {
                        params,
                        ret: Box::new(self.meta.ty_or_error(call_id)),
                        c: false,
                    };
                    let global = Expr {
                        id: self.derived(callee.id, fn_ty),
                        kind: ExprKind::Global(target),
                    };
                    let value = std::mem::replace(&mut **callee, global);
                    let recv = Expr {
                        id: self.derived(value.id, recv_ty),
                        kind: ExprKind::Ref {
                            mutable: false,
                            place: Box::new(value),
                        },
                    };
                    call_args_exprs.insert(0, recv);
                    *dispatch = Dispatch::Static;
                }
                other => self.report_unresolved_func(call_id, &other),
            },
            Dispatch::Generic {
                trait_def,
                method,
                self_ty,
                trait_args,
            } => {
                let (trait_def, method) = (*trait_def, *method);
                let (self_ty, trait_args) = (self_ty.clone(), trait_args.clone());
                // A parameter instantiated at the trait's own object type —
                // `impl <I: Iterator> Iterator for *mut I` at `I = dyn
                // Iterator` — has no impl to select: the object's vtable is
                // the impl, so the call goes through it.
                if let Ty::Ptr { inner, .. } = &self_ty
                    && matches!(&**inner, Ty::Dyn { def, .. }
                        if self.defs.resolve_alias(*def) == trait_def)
                {
                    *dispatch = Dispatch::Virtual { trait_def, method };
                    return;
                }
                let call_args = recorded.unwrap_or_default();
                match self.select(linked, trait_def, method, &self_ty, &trait_args, &call_args) {
                    Some((target, targs)) => {
                        let def = self.reach(linked, target, targs, depth);
                        *dispatch = Dispatch::Static;
                        callee.kind = ExprKind::Global(def);
                    }
                    // Inference proved an impl exists — that is what satisfying
                    // the bound *was* — so failing to find one here is a defect
                    // in this pass, not in the program. Saying so is better than
                    // leaving a call the next stage will trip over silently.
                    None => self.report_unresolved(e.id, trait_def, &self_ty),
                }
            }
            Dispatch::Static => {
                let ExprKind::Global(target) = callee.kind else {
                    return;
                };
                // A method of a trait called directly on a receiver whose type
                // is now concrete: the call a default body makes on `self`,
                // written against the trait's own `Self` and meaningful only
                // once an instantiation said what that is.
                if let Some(trait_def) = self.default_body_of(target) {
                    let recv = match linked.ty(trait_def).map(|t| &t.kind) {
                        Some(super::TypeDefKind::Trait { methods, .. }) => {
                            methods.iter().find(|m| m.def == target).map(|m| m.recv)
                        }
                        _ => None,
                    };
                    let has_receiver = recv.is_some_and(|r| r != super::Recv::None);
                    // `Self` is the receiver less the pointer a `self: *Self`
                    // put on it; a `self: Self` receiver is `Self` as it is,
                    // pointer or not (`impl Iterator for *mut I`).
                    let by_ptr = matches!(recv, Some(super::Recv::Ptr | super::Recv::MutPtr));
                    let receiver = has_receiver
                        .then_some(callee_ty.as_ref())
                        .flatten()
                        .and_then(|t| match t {
                            Ty::Func { params, .. } => params.first().cloned(),
                            _ => None,
                        })
                        .filter(|t| {
                            let t = if by_ptr { strip_ptr(t) } else { t.clone() };
                            !matches!(t, Ty::Dyn { .. })
                                && !matches!(t, Ty::Nominal { def, .. } if def == trait_def)
                        });
                    if let Some(self_ty) = receiver {
                        let call_args = recorded.clone().unwrap_or_default();
                        if let Some((to, targs)) =
                            self.select(linked, trait_def, target, &self_ty, &[], &call_args)
                        {
                            let def = self.reach(linked, to, targs, depth);
                            callee.kind = ExprKind::Global(def);
                            return;
                        }
                    }
                }
                if !linked.contains(target) {
                    return;
                }
                let args = match recorded {
                    Some(a) => a,
                    None => self.args_from_signature(linked, target, callee_ty.as_ref()),
                };
                let def = self.reach(linked, target, args, depth);
                callee.kind = ExprKind::Global(def);
            }
        }
    }

    /// Recover a call's generic arguments from the shape of its callee.
    ///
    /// The ordinary route is the [`Instantiation`] inference recorded, and it is
    /// the one to trust. An **operator** call has none: `a + b` picks its impl
    /// through trait selection rather than through the generic-instantiation
    /// path, so nothing along the way had an argument list to record. What it
    /// does have is the callee's type, reconstructed by lowering from the
    /// already-concrete operands — so matching the declaration's signature
    /// against it says what each parameter must be.
    ///
    /// This is exactly the derivation the recorded form exists to avoid, kept as
    /// the narrow fallback it is sound for: here both signatures are in hand and
    /// the arguments all appear in them, which is the case the recorded form
    /// covers and this one cannot.
    fn args_from_signature(
        &self,
        linked: &Linked,
        target: DefId,
        concrete: Option<&Ty>,
    ) -> Vec<GenericArg> {
        let params = self.generics_of(linked, target);
        if params.is_empty() {
            return Vec::new();
        }
        let (Some(f), Some(concrete)) = (linked.get(target), concrete) else {
            return Vec::new();
        };
        let Some(declared) = self.meta.ty(f.id) else {
            return Vec::new();
        };
        let mut bindings = Subst::default();
        match_ty(&params, &declared, concrete, &mut bindings);
        params
            .iter()
            .map(|p| match bindings.consts.get(p) {
                Some(k) => GenericArg::Const(k.clone()),
                None => GenericArg::Ty(bindings.tys.get(p).cloned().unwrap_or(Ty::Error)),
            })
            .collect()
    }

    /// Queue every method the vtable of `concrete` for `trait_def` will hold,
    /// and record **which** of them fills each slot.
    ///
    /// The slot order is the trait's declaration order, which
    /// [`TypeDefKind::Trait`](super::TypeDefKind::Trait) fixes for exactly this
    /// purpose, and walking it is also what makes two builds of one program
    /// identical — the impl's own member map is a `HashMap`, whose order varies
    /// between runs.
    ///
    /// Recording the answer is this pass's job for the same reason naming is:
    /// which function a slot holds is a question about *identity*, and the
    /// instantiated function that fills it does not exist until this pass makes
    /// it. The LIR lowering builds the vtable constant out of this (§7b) rather
    /// than re-selecting the impl, which would be a second implementation of the
    /// selection free to disagree with the first.
    fn reach_vtable(
        &mut self,
        linked: &Linked,
        trait_def: DefId,
        concrete: &Ty,
        depth: u32,
        at: IrId,
    ) {
        let is_func = self
            .defs
            .get(trait_def)
            .lang
            .as_ref()
            .is_some_and(|l| l.as_str() == "func");
        if is_func && !matches!(concrete, Ty::Nominal { .. }) {
            let mut d = Diagnostic::error(format!(
                "`{}` cannot be a `*dyn Func`: a function pointer has no closure behind it",
                concrete.display(self.defs)
            ));
            if let Some(span) = self.meta.span(at) {
                d = d.with_primary(span, "");
            }
            self.out.push(d.with_note(
                "wrap it in a closure, `{ x in f(x) }`, to store it as a trait object".to_string(),
            ));
            return;
        }
        if let Some(mut slots) = self.vtable_slots(linked, trait_def, concrete, depth) {
            slots.object = match self.meta.ty(at) {
                Some(Ty::Ptr { inner, .. }) => Some(*inner),
                other => other,
            };
            self.meta.set(at, slots);
        }
    }

    /// [`Mono::reach_vtable`] without recording the answer anywhere.
    fn vtable_slots(
        &mut self,
        linked: &Linked,
        trait_def: DefId,
        concrete: &Ty,
        depth: u32,
    ) -> Option<VtableSlots> {
        // `Func` has no impl to read slots off (§5.5). Its one slot is a
        // closure's own `call`, at the closure type's arguments.
        if self
            .defs
            .get(trait_def)
            .lang
            .as_ref()
            .is_some_and(|l| l.as_str() == "func")
        {
            let Ty::Nominal { def, args } = concrete else {
                return None;
            };
            if self.defs.get(*def).kind != DefKind::Closure {
                return None;
            }
            let call = *self.defs.get(*def).ns.members.get(&Symbol::new("call"))?;
            let targs = args.iter().cloned().map(GenericArg::Ty).collect();
            let f = self.reach(linked, call, targs, depth);
            return Some(VtableSlots {
                trait_def,
                concrete: concrete.clone(),
                slots: vec![Some(f)],
                object: None,
            });
        }
        // A vtable is built for a trait as a *type* (`*dyn Trait`), which has no
        // arguments to give — `dyn Add.<f64>` would carry them in the type
        // itself, and object safety is a separate question. Nothing to match.
        let (i, bindings) = self.match_impl(linked, trait_def, concrete, &[])?;
        let methods: Vec<(Symbol, DefId, bool)> = match linked.ty(trait_def).map(|t| &t.kind) {
            Some(super::TypeDefKind::Trait { methods, .. }) => methods
                .iter()
                .map(|m| (m.name.clone(), m.def, m.sized_self))
                .collect(),
            _ => Vec::new(),
        };
        let mut slots = Vec::with_capacity(methods.len());
        for (name, decl, sized_self) in methods {
            // A `<Self: Sized>` method is never called through the table, so
            // its slot stays empty rather than instantiating it for nothing.
            if sized_self {
                slots.push(None);
                continue;
            }
            // An impl that does not override a method still supplies it when the
            // trait gave it a default body; that body belongs to the trait, so
            // the trait's own declaration is the function to put in the slot.
            let target = self.impls.impls[i]
                .members
                .get(&name)
                .copied()
                .filter(|&m| linked.contains(m))
                .unwrap_or(decl);
            if self.defs.get(target).kind != DefKind::Func || !linked.contains(target) {
                slots.push(None);
                continue;
            }
            // A vtable slot takes no generic arguments of its own — that is what
            // object safety guarantees — so the impl's are the whole list.
            let mut args = self.inherited_args(linked, target, &bindings);
            if target == decl {
                args.push(GenericArg::Ty(concrete.clone()));
            }
            slots.push(Some(self.reach(linked, target, args, depth)));
        }
        Some(VtableSlots {
            trait_def,
            concrete: concrete.clone(),
            slots,
            object: None,
        })
    }

    /// Every vtable a `member_dyn.<T>` can hand out: one per member of `T`, for
    /// the trait its result type names.
    ///
    /// This is the call-graph edge the intrinsic is. Nothing else in the
    /// program names the members' impls, so without it they would never be
    /// instantiated — the same reason a `DynCast` reaches its vtable.
    fn reach_member_vtables(
        &mut self,
        linked: &Linked,
        trait_def: DefId,
        owner: &Ty,
        depth: u32,
        at: IrId,
    ) {
        let mut tables = Vec::new();
        for (name, member) in member_types(linked, self.meta, owner) {
            let slots = self.vtable_slots(linked, trait_def, &member, depth);
            if slots.is_none() {
                let mut d = Diagnostic::error(format!(
                    "member `{name}` of `{}` is a `{}`, which does not implement `{}`",
                    owner.display(self.defs),
                    member.display(self.defs),
                    self.defs.canonical_string(trait_def),
                ));
                if let Some(span) = self.meta.span(at) {
                    d = d.with_primary(span, "a trait object is made for every member here");
                }
                self.out.push(d);
            }
            tables.push(slots);
        }
        self.meta.set(at, MemberVtables(tables));
    }

    // ===< Selecting the impl a bound stood for >===

    /// Turn a call on a bound into the function it really calls.
    ///
    /// `self_ty` is concrete by now — that is what instantiating the enclosing
    /// function did to it — so the search is a *match* rather than a unification:
    /// each candidate impl's target is a pattern whose holes are its own
    /// generics, and matching binds them.
    ///
    /// The returned arguments are the two halves of [`Generics`] joined back
    /// together: the method's own come from the call site (the trait's
    /// declaration and the impl's list the same ones, so they line up by
    /// position), the impl's from the match.
    fn select(
        &self,
        linked: &Linked,
        trait_def: DefId,
        method: DefId,
        self_ty: &Ty,
        trait_args: &[Ty],
        call_args: &[GenericArg],
    ) -> Option<(DefId, Vec<GenericArg>)> {
        let name = self.defs.get(method).name.clone();
        // A receiver by pointer arrives as the `self` parameter's type, `*X`, and
        // the impl is for `X`. Matching `*X` first let a blanket `impl <T> Trait
        // for T` claim it at `T = *X` before `impl Trait for X` was tried, so the
        // pointer comes off exactly when the declaration says it is there.
        let by_ptr = match linked.ty(trait_def).map(|t| &t.kind) {
            Some(super::TypeDefKind::Trait { methods, .. }) => methods.iter().any(|m| {
                m.def == method && matches!(m.recv, super::Recv::Ptr | super::Recv::MutPtr)
            }),
            _ => false,
        };
        let matched = match self_ty {
            Ty::Ptr { inner, .. } if by_ptr => {
                self.match_impl_exact(linked, trait_def, inner, trait_args)
            }
            _ => self.match_impl(linked, trait_def, self_ty, trait_args),
        };
        let (i, bindings) = matched?;
        let target = self.impls.impls[i]
            .members
            .get(&name)
            .copied()
            // An impl that does not override the method still supplies it when
            // the trait declared a default body. The default's code belongs to
            // the trait, so that is the function to call.
            .filter(|&m| linked.contains(m))
            .unwrap_or(method);
        if !linked.contains(target) {
            return None;
        }
        let own = self.own_count(linked, target);
        let mut args: Vec<GenericArg> = call_args.iter().take(own).cloned().collect();
        args.extend(self.inherited_args(linked, target, &bindings));
        // `Self` is the receiver, less the pointer a `self: *Self` put on it.
        // A `self: Self` method's receiver *is* `Self`, even when that is a
        // pointer: `impl Iterator for *mut I` maps the pointer.
        if target == method && self.default_body_of(target).is_some() {
            let self_ty = if by_ptr {
                strip_ptr(self_ty)
            } else {
                self_ty.clone()
            };
            args.push(GenericArg::Ty(self_ty));
        }
        Some((target, args))
    }

    /// The trait `def` is a default method body of, if it is one.
    ///
    /// A default body is written once and means something different for every
    /// implementing type: its `Self` is the trait's own nominal type until an
    /// instantiation binds it. So it is instantiated per `Self`, with that type
    /// as one argument past the ones it declares.
    /// Point a default body's associated items at the ones the impl supplies.
    ///
    /// A trait's `Bits :: type` and `BITS: u16` are declarations, not answers:
    /// the answer is in whichever impl applies to this `Self`. An associated
    /// **type** is substituted as a type, using what the impl's binding was
    /// resolved to rather than the binding's own def — a layout query on the
    /// binding reads nothing, because a binding is a name and not a type. An
    /// associated **constant** is an [`ExprKind::Global`] naming the
    /// declaration, so it is remapped by id.
    ///
    /// An impl supplying neither leaves both alone, which is right: what the
    /// body already refers to is then the trait's own default.
    fn bind_assoc_items(
        &mut self,
        linked: &Linked,
        trait_def: DefId,
        self_ty: &Ty,
        subst: &mut Subst,
        assoc: &mut HashMap<DefId, DefId>,
    ) {
        let Some((i, bindings)) = self.match_impl(linked, trait_def, self_ty, &[]) else {
            return;
        };
        let imp = self.impls.impls[i].clone();
        let chosen = imp.typed.map(|t| t.assoc).unwrap_or_default();
        for (name, &decl) in &self.defs.get(trait_def).ns.members.clone() {
            let decl = self.defs.resolve_alias(decl);
            match self.defs.get(decl).kind {
                DefKind::TypeAlias => {
                    // The impl's own generics may appear in what it chose —
                    // `impl <T> Holder for Box.<T> { Item :: T }` — and the
                    // match above is what bound them.
                    if let Some(t) = chosen.get(name)
                        && !subst.tys.contains_key(&decl)
                    {
                        subst.tys.insert(decl, subst_ty(&bindings, t));
                    }
                }
                DefKind::Const => {
                    if let Some(&supplied) = imp.members.get(name) {
                        let supplied = self.defs.resolve_alias(supplied);
                        if supplied != decl && !assoc.contains_key(&decl) {
                            assoc.insert(decl, supplied);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn default_body_of(&self, def: DefId) -> Option<DefId> {
        let parent = self.defs.get(def).parent?;
        (self.defs.get(parent).kind == DefKind::Trait).then_some(parent)
    }

    /// The arguments `target` inherits from the impl it belongs to, read out of
    /// the match that selected that impl.
    fn inherited_args(&self, linked: &Linked, target: DefId, bindings: &Subst) -> Vec<GenericArg> {
        let params = self.generics_of(linked, target);
        let own = self.own_count(linked, target);
        params[own.min(params.len())..]
            .iter()
            .map(|p| match bindings.consts.get(p) {
                Some(k) => GenericArg::Const(k.clone()),
                None => GenericArg::Ty(bindings.tys.get(p).cloned().unwrap_or(Ty::Error)),
            })
            .collect()
    }

    /// The impl of `trait_def` whose target matches `self_ty`, and what matching
    /// it bound the impl's generics to.
    ///
    /// A concrete target beats a blanket one (`impl <T> Trait for T`), exactly
    /// as it does during inference: the specific answer is the one the program
    /// meant. Nothing else needs ranking here, because inference already proved
    /// the choice is unambiguous — this is re-deriving a settled answer, not
    /// making it again.
    fn match_impl(
        &self,
        linked: &Linked,
        trait_def: DefId,
        self_ty: &Ty,
        trait_args: &[Ty],
    ) -> Option<(usize, Subst)> {
        // A method's `self` may be declared by pointer (`func (self: *Self)`),
        // and a `Dispatch::Generic` records the **parameter's** type — so the
        // receiver of `d.weight()` on a `*D` arrives here as `*Entity` while the
        // impl is written `impl Describe for Entity`. Try the type as written
        // first, so an impl really written for a pointer still wins, then
        // through it.
        self.match_impl_exact(linked, trait_def, self_ty, trait_args)
            .or_else(|| {
                let inner = strip_ptr(self_ty);
                (inner != *self_ty)
                    .then(|| self.match_impl_exact(linked, trait_def, &inner, trait_args))?
            })
            // A `distinct` type with no impl of its own inherits its
            // representation's (§2.4), as inference's `select` decided: `isize`
            // answers a bound with `i64`'s impl.
            .or_else(|| {
                self.match_through_distinct(linked, trait_def, &strip_ptr(self_ty), trait_args)
            })
    }

    fn match_through_distinct(
        &self,
        linked: &Linked,
        trait_def: DefId,
        self_ty: &Ty,
        trait_args: &[Ty],
    ) -> Option<(usize, Subst)> {
        let Ty::Nominal { def, .. } = self_ty else {
            return None;
        };
        if !matches!(linked.ty(*def)?.kind, super::TypeDefKind::Distinct { .. }) {
            return None;
        }
        let (_, repr) = member_types(linked, &self.meta, self_ty)
            .into_iter()
            .next()?;
        self.match_impl(linked, trait_def, &repr, trait_args)
    }

    fn match_impl_exact(
        &self,
        linked: &Linked,
        trait_def: DefId,
        self_ty: &Ty,
        trait_args: &[Ty],
    ) -> Option<(usize, Subst)> {
        let mut best: Option<(u8, usize, Subst)> = None;
        for (i, imp) in self.impls.impls.iter().enumerate() {
            if imp.trait_def != Some(trait_def) {
                continue;
            }
            let Some(target) = self.targets.get(i) else {
                continue;
            };
            let mut bindings = Subst::default();
            if !match_ty(&imp.generics, &target.self_ty, self_ty, &mut bindings) {
                continue;
            }
            // The trait's own arguments are the other half of the question, and
            // the only half when two impls agree about the self type: `impl
            // Add.<f64> for Vec3` beside `impl Add.<i32> for Vec3` is coherent
            // (§4.9) and both match `Vec3`. A bound that wrote no arguments does
            // not constrain them — a trait that takes none is the usual reason —
            // so an empty list matches anything rather than only an impl that
            // also wrote none.
            if !trait_args.is_empty() {
                if target.trait_args.len() != trait_args.len() {
                    continue;
                }
                let ok = target
                    .trait_args
                    .iter()
                    .zip(trait_args)
                    .all(|(p, a)| match_ty(&imp.generics, p, a, &mut bindings));
                if !ok {
                    continue;
                }
            }
            // A bounded blanket impl beats a bare one — but only where its
            // bounds hold for the type in hand, which inference never had to
            // ask about an impl it reached through a vtable (`member_dyn`).
            // A bound it cannot see an impl for drops it below every other
            // candidate rather than out of the running: a bound a builtin row
            // answers has no impl here to find.
            let mut score = imp.specificity(self.defs);
            if score == 2 && !self.bounds_hold(linked, i, &bindings) {
                score = 0;
            }
            if best.as_ref().is_none_or(|(b, _, _)| score > *b) {
                best = Some((score, i, bindings));
            }
        }
        let (_, i, mut b) = best?;
        self.complete_impl_bindings(linked, i, &mut b);
        Some((i, b))
    }

    /// Whether the self parameter of the blanket impl `i`, bound as `bindings`
    /// says, has an impl of each trait that bounds it.
    fn bounds_hold(&self, linked: &Linked, i: usize, bindings: &Subst) -> bool {
        let imp = &self.impls.impls[i];
        let Some(head) = imp.self_head else {
            return true;
        };
        let Some(ty) = bindings.tys.get(&head) else {
            return true;
        };
        let bounds = self.defs.get(head).param_bounds.clone().unwrap_or_default();
        bounds.iter().all(|&t| {
            let lang = self
                .defs
                .get(t)
                .lang
                .as_ref()
                .map(|l| l.as_str().to_string());
            matches!(lang.as_deref(), Some("func" | "sized"))
                || self.match_impl(linked, t, ty, &[]).is_some()
        })
    }

    /// Bind what matching the target could not: the impl parameters its **bounds**
    /// fix. `impl <I: Iterator, B, F: Func(I.Item) -> B> Iterator for Map.<I, F>`
    /// matched against `Map.<Count, {closure}>` knows `I` and `F` and nothing
    /// else; `I.Item` is `Count`'s impl's answer, `F.Output` the closure's, and
    /// `B` is whatever the bound pinned `F.Output` to — so each associated-type
    /// parameter is projected from its now-concrete base, and matched against
    /// its pin, until nothing new is learned.
    ///
    /// Inference solved the same equations with variables (see
    /// `Inferer::register_impl_bounds`); this re-derives the answer for the
    /// concrete types, which is what an instantiation is named and laid out by.
    fn complete_impl_bindings(&self, linked: &Linked, i: usize, bindings: &mut Subst) {
        let generics = self.impls.impls[i].generics.clone();
        let mut order = generics.clone();
        let mut k = 0;
        while k < order.len() {
            let mut kids: Vec<(Symbol, DefId)> = self
                .defs
                .get(order[k])
                .ns
                .members
                .iter()
                .filter(|&(_, &m)| self.defs.get(m).projection.is_some())
                .map(|(n, &m)| (n.clone(), m))
                .collect();
            kids.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, m) in kids {
                if !order.contains(&m) {
                    order.push(m);
                }
            }
            k += 1;
        }
        if order.len() == generics.len() {
            return;
        }
        let pins: Vec<Option<Ty>> = order
            .iter()
            .map(|&d| match self.decls.get(&d) {
                Some(crate::sema::decl::Decl::Param(p)) => p.pinned.clone(),
                _ => None,
            })
            .collect();
        for _ in 0..order.len() {
            let before = bindings.tys.len();
            for (j, &d) in order.iter().enumerate().skip(generics.len()) {
                let Some(p) = self.defs.get(d).projection.clone() else {
                    continue;
                };
                if !bindings.tys.contains_key(&d)
                    && let Some(base) = bindings.tys.get(&p.base).cloned()
                    && let Some(t) = self.project(linked, &base, p.trait_def, &p.assoc)
                {
                    bindings.tys.insert(d, t);
                }
                if let (Some(t), Some(pin)) = (bindings.tys.get(&d).cloned(), &pins[j]) {
                    match_ty(&order, pin, &t, bindings);
                }
            }
            if bindings.tys.len() == before {
                break;
            }
        }
    }

    /// `<base as trait_def>.assoc` for a concrete `base`: a callable's own
    /// signature for `Func` (§5.5), and otherwise the matching impl's binding.
    fn project(&self, linked: &Linked, base: &Ty, trait_def: DefId, assoc: &Symbol) -> Option<Ty> {
        // A trait object carries its associated types in its type.
        if let Ty::Dyn { def, assoc: pins } = base
            && self.defs.resolve_alias(*def) == trait_def
        {
            return pins
                .iter()
                .find(|(n, _)| n == assoc)
                .map(|(_, t)| t.clone());
        }
        let is_func = self
            .defs
            .get(trait_def)
            .lang
            .as_ref()
            .is_some_and(|l| l.as_str() == "func");
        if is_func {
            let (params, ret) = match base {
                Ty::Func { params, ret, .. } => (params.clone(), (**ret).clone()),
                Ty::Nominal { def, args } if self.defs.get(*def).kind == DefKind::Closure => {
                    // A closure's call is lifted into its `call`, whose first
                    // parameter is the closure itself and whose generics are
                    // the closure type's arguments.
                    let call = *self.defs.get(*def).ns.members.get(&Symbol::new("call"))?;
                    let f = linked.get(call)?;
                    let Some(Ty::Func { params, ret, .. }) = self.meta.ty(f.id) else {
                        return None;
                    };
                    let mut map = Subst::default();
                    for (p, a) in self.generics_of(linked, call).iter().zip(args) {
                        map.tys.insert(*p, a.clone());
                    }
                    let params = params.iter().skip(1).map(|t| subst_ty(&map, t)).collect();
                    (params, subst_ty(&map, &ret))
                }
                _ => return None,
            };
            return Some(match assoc.as_str() {
                "Args" if params.is_empty() => Ty::Void,
                "Args" => Ty::Tuple(params),
                _ => ret,
            });
        }
        let (j, b) = self.match_impl(linked, trait_def, base, &[])?;
        let chosen = self.impls.impls[j].typed.as_ref()?.assoc.get(assoc)?;
        Some(subst_ty(&b, chosen))
    }

    fn report_unresolved(&mut self, at: IrId, trait_def: DefId, self_ty: &Ty) {
        // A call on a `v.[m]`: the member was assumed to implement the trait,
        // and this copy's does not.
        if self.per_copy.contains(&at) {
            let message = format!(
                "`{}` does not implement `{}`, which this call needs",
                self_ty.display(self.defs),
                self.defs.canonical_string(trait_def),
            );
            return self.operand_error(at, message);
        }
        let mut d = Diagnostic::error(format!(
            "internal: no impl of `{}` for `{}` at monomorphization",
            self.defs.canonical_string(trait_def),
            self_ty.display(self.defs)
        ));
        if let Some(span) = self.meta.span(at) {
            d = d.with_primary(span, "this call has no callee");
        }
        self.out.push(d.with_note(
            "the bound was satisfied during inference, so this is a compiler defect".to_string(),
        ));
    }

    /// A fresh node standing where `from` stands, of type `ty`.
    fn derived(&self, from: IrId, ty: Ty) -> IrId {
        let id = self.meta.fresh();
        if let Some(span) = self.meta.span(from) {
            self.meta.set_span(id, span);
        }
        self.meta.set_ty(id, ty);
        id
    }

    /// The `Func` counterpart of [`Mono::report_unresolved`]: a call on a value
    /// whose type turned out to be nothing that can be called.
    fn report_unresolved_func(&mut self, at: IrId, self_ty: &Ty) {
        let mut d = Diagnostic::error(format!(
            "internal: `{}` is not callable at monomorphization",
            self_ty.display(self.defs)
        ));
        if let Some(span) = self.meta.span(at) {
            d = d.with_primary(span, "this call has no callee");
        }
        self.out.push(d.with_note(
            "inference proved it implements `Func`, so this is a compiler defect".to_string(),
        ));
    }
}

// ===< The walk over one concrete function >===

/// Walks a concrete function, handing every call to [`Mono::rewrite_call`].
///
/// It is a [`VisitorMut`] rather than a hand-written recursion so that a node
/// shape added to the IR later reaches this pass by default instead of silently
/// not being walked.
struct Rewriter<'a, 'b> {
    mono: &'b mut Mono<'a>,
    linked: &'b Linked,
    /// How deep the function being walked is. Everything it reaches is one
    /// deeper — see [`INSTANTIATION_DEPTH`].
    depth: u32,
}

impl VisitorMut for Rewriter<'_, '_> {
    fn visit_expr(&mut self, expr: &mut Expr) {
        match &expr.kind {
            ExprKind::Binary { .. } | ExprKind::Unary { .. } => {
                self.mono.lower_operator(self.linked, expr);
            }
            ExprKind::Intrinsic { name, args } if name.as_str() == "cast" && args.len() == 1 => {
                self.mono.check_literal(self.linked, expr);
            }
            _ => {}
        }
        self.mono.check_coerce(expr);
        match &expr.kind {
            // A call whose bounds a `v.[m]` was assumed to meet, and this copy's
            // member does not: there is no instantiation to reach.
            ExprKind::Call { callee, .. }
                if !self.mono.bounds_met(self.linked, callee.id)
                    | !self.mono.bounds_met(self.linked, expr.id) => {}
            ExprKind::Call { .. } => self.mono.rewrite_call(self.linked, expr, self.depth + 1),
            // `member_dyn.<T>` makes a trait object for whichever member it is
            // handed, so every member's vtable is an edge from here.
            ExprKind::Intrinsic { name, .. } if name.as_str() == "member_dyn" => {
                let owner = match self.mono.meta.get::<Instantiation>(expr.id) {
                    Some(Instantiation(args)) => match args.first() {
                        Some(GenericArg::Ty(t)) => Some(t.clone()),
                        _ => None,
                    },
                    None => None,
                };
                if let (Some(owner), Some(t)) = (owner, dyn_trait(self.mono.meta, expr.id)) {
                    self.mono
                        .reach_member_vtables(self.linked, t, &owner, self.depth + 1, expr.id);
                }
            }
            // A `*T` unsized to `*dyn Trait` is a call-graph edge with no call
            // in it: the vtable built for `concrete` holds that impl's methods,
            // and something will later jump through one of them. Nothing else in
            // the program mentions those methods, so without this they would
            // never be instantiated and the vtable would have holes.
            // One a `<trait Tr>` parameter's object, or a pointee known only
            // per copy, was assumed to have: this copy may not.
            ExprKind::DynCast { .. } if !self.mono.bounds_met(self.linked, expr.id) => {}
            ExprKind::DynCast { concrete, .. } => {
                let concrete = concrete.clone();
                if let Some(t) = dyn_trait(self.mono.meta, expr.id) {
                    self.mono
                        .reach_vtable(self.linked, t, &concrete, self.depth + 1, expr.id);
                }
            }
            _ => {}
        }
        walk_expr_mut(self, expr);
    }
}

// ===< Operators whose operands turned out not to be primitives >===

impl Mono<'_> {
    /// Whether `ty` is one the machine's own operators apply to: a number, a
    /// `bool`, a `char`, a pointer, or a `distinct` over one of those (§6.13).
    fn is_primitive(&self, linked: &Linked, ty: &Ty) -> bool {
        match ty {
            Ty::Int { .. }
            | Ty::Float(_)
            | Ty::ComptimeInt
            | Ty::ComptimeFloat
            | Ty::Bool
            | Ty::Char
            | Ty::Ptr { .. }
            | Ty::Func { .. }
            | Ty::Never
            | Ty::Error => true,
            Ty::Nominal { def, .. }
                if matches!(
                    linked.ty(*def).map(|t| &t.kind),
                    Some(super::TypeDefKind::Distinct { .. })
                ) =>
            {
                member_types(linked, self.meta, ty)
                    .first()
                    .is_some_and(|(_, repr)| self.is_primitive(linked, repr))
            }
            _ => false,
        }
    }

    /// Whether `ty` is a number, or a `distinct` over one.
    fn is_numeric(&self, linked: &Linked, ty: &Ty, int_only: bool) -> bool {
        match ty {
            Ty::Int { .. } | Ty::ComptimeInt => true,
            Ty::Float(_) | Ty::ComptimeFloat => !int_only,
            Ty::Never | Ty::Error => true,
            Ty::Nominal { .. } => {
                member_types(linked, self.meta, ty)
                    .first()
                    .is_some_and(|(_, repr)| {
                        self.is_primitive(linked, ty) && self.is_numeric(linked, repr, int_only)
                    })
            }
            _ => false,
        }
    }

    /// Turn an operator left primitive into the call it is for its operands.
    ///
    /// Inference lowers an operator on a type parameter or on a `v.[m]` as the
    /// machine's own (§6.13): neither has an impl to name before an
    /// instantiation says what the operand is. Now it has said: a number keeps
    /// the instruction, and anything else calls its operator trait — `Add.add`
    /// for `+`, `Eq.eq` for `==` (negated for `!=`), `Ord.cmp` and a test of
    /// the `Ordering` for `<`, `<=`, `>`, `>=` — through the bound, which
    /// [`Mono::rewrite_call`] then resolves. An operand a `v.[m]` assumed fit
    /// and which is not is reported here, in its copy.
    fn lower_operator(&mut self, linked: &Linked, expr: &mut Expr) {
        use crate::parser::ast::{BinOp, UnOp};
        let (op, operands): (&str, Vec<Ty>) = match &expr.kind {
            ExprKind::Binary { op, lhs, rhs } => (
                match op {
                    BinOp::And | BinOp::Or => return,
                    BinOp::Eq => "==",
                    BinOp::Ne => "!=",
                    BinOp::Lt => "<",
                    BinOp::Le => "<=",
                    BinOp::Gt => ">",
                    BinOp::Ge => ">=",
                    BinOp::Add => "+",
                    BinOp::Sub => "-",
                    BinOp::Mul => "*",
                    BinOp::Div => "/",
                    BinOp::Rem => "%",
                    BinOp::BitAnd => "&",
                    BinOp::BitOr => "|",
                    BinOp::BitXor => "^",
                    BinOp::Shl => "<<",
                    BinOp::Shr => ">>",
                },
                vec![self.meta.ty_or_error(lhs.id), self.meta.ty_or_error(rhs.id)],
            ),
            ExprKind::Unary { op, operand } => (
                match op {
                    UnOp::Neg => "neg",
                    UnOp::BitNot => "~",
                    _ => return,
                },
                vec![self.meta.ty_or_error(operand.id)],
            ),
            _ => return,
        };
        let lty = operands[0].clone();
        let (lang, method) = match op {
            "==" | "!=" => ("eq", "eq"),
            "<" | "<=" | ">" | ">=" => ("ord", "cmp"),
            "+" => ("add", "add"),
            "-" => ("sub", "sub"),
            "*" => ("mul", "mul"),
            "/" => ("div", "div"),
            "%" => ("rem", "rem"),
            "&" => ("bitand", "bitand"),
            "|" => ("bitor", "bitor"),
            "^" => ("bitxor", "bitxor"),
            "<<" => ("shl", "shl"),
            ">>" => ("shr", "shr"),
            "neg" => ("neg", "neg"),
            _ => ("bitnot", "bitnot"),
        };
        if self.is_primitive(linked, &lty) {
            let compare = matches!(lang, "eq" | "ord");
            let int_only = matches!(
                lang,
                "bitand" | "bitor" | "bitxor" | "shl" | "shr" | "bitnot"
            );
            if !compare && !self.is_numeric(linked, &lty, int_only) {
                let what = if int_only { "integers" } else { "numbers" };
                let shown = if op == "neg" { "-" } else { op };
                self.operand_error(
                    expr.id,
                    format!(
                        "`{shown}` needs {what}, and this operand is a `{}`",
                        lty.display(self.defs)
                    ),
                );
                expr.kind = ExprKind::Error;
            }
            return;
        }
        let trait_def = self.lang.get(lang).copied();
        let decl = trait_def.and_then(|t| {
            self.defs
                .get(t)
                .ns
                .members
                .get(&Symbol::new(method))
                .copied()
        });
        let (Some(trait_def), Some(decl)) = (trait_def, decl) else {
            return;
        };
        let trait_args: Vec<Ty> = match lang {
            "eq" | "ord" | "neg" | "bitnot" => Vec::new(),
            _ => operands.get(1).cloned().into_iter().collect(),
        };
        if self
            .match_impl(linked, trait_def, &lty, &trait_args)
            .is_none()
        {
            let shown = if op == "neg" { "-" } else { op };
            self.operand_error(
                expr.id,
                format!(
                    "`{}` has no `{shown}`: it does not implement `{}`",
                    lty.display(self.defs),
                    self.defs.canonical_string(trait_def)
                ),
            );
            expr.kind = ExprKind::Error;
            return;
        }
        let ret = match lang {
            "eq" => Ty::Bool,
            "ord" => match self.lang.get("ordering") {
                Some(&d) => Ty::Nominal {
                    def: d,
                    args: Vec::new(),
                },
                None => return,
            },
            _ => self.meta.ty_or_error(expr.id),
        };
        let args = match std::mem::replace(&mut expr.kind, ExprKind::Error) {
            ExprKind::Binary { lhs, rhs, .. } => vec![*lhs, *rhs],
            ExprKind::Unary { operand, .. } => vec![*operand],
            _ => return,
        };
        let callee = Expr {
            id: self.derived(
                expr.id,
                Ty::Func {
                    params: operands.clone(),
                    ret: Box::new(ret.clone()),
                    c: false,
                },
            ),
            kind: ExprKind::Global(decl),
        };
        let call = Expr {
            id: self.derived(expr.id, ret.clone()),
            kind: ExprKind::Call {
                callee: Box::new(callee),
                args,
                builtin: None,
                dispatch: Dispatch::Generic {
                    trait_def,
                    method: decl,
                    self_ty: lty,
                    trait_args,
                },
            },
        };
        expr.kind = match op {
            "!=" => ExprKind::Unary {
                op: UnOp::Not,
                operand: Box::new(call),
            },
            "<" | "<=" | ">" | ">=" => {
                // Which single `Ordering` answers the relation, and whether
                // landing on it means `true` — as `sema::lower` tests one.
                let (variant, hit) = match op {
                    "<" => ("less", true),
                    ">=" => ("less", false),
                    ">" => ("greater", true),
                    _ => ("greater", false),
                };
                let at = expr.id;
                let arm = |this: &Self, pattern: PatternKind, value: bool| Arm {
                    id: this.derived(at, Ty::Bool),
                    pattern: Pattern {
                        id: this.derived(at, ret.clone()),
                        kind: pattern,
                    },
                    guard: None,
                    body: Expr {
                        id: this.derived(at, Ty::Bool),
                        kind: ExprKind::Lit(Lit::Bool(value)),
                    },
                };
                let arms = vec![
                    arm(
                        self,
                        PatternKind::Variant {
                            name: Symbol::new(variant),
                            sub: Vec::new(),
                        },
                        hit,
                    ),
                    arm(self, PatternKind::Wildcard, !hit),
                ];
                ExprKind::Match {
                    scrutinee: Box::new(call),
                    arms,
                }
            }
            _ => call.kind,
        };
    }

    /// Check a `cast` of a `v.[m]`, and a literal inference settled on the
    /// type of one: in this copy the member has to be a number, a `bool`, a
    /// `char` or a pointer to be cast, and a number for a number literal to
    /// become one.
    fn check_literal(&mut self, linked: &Linked, expr: &mut Expr) {
        let ExprKind::Intrinsic { args, .. } = &expr.kind else {
            return;
        };
        let from = self.meta.ty_or_error(args[0].id);
        if self.per_copy.contains(&expr.id) && !self.meta.has::<ImplicitCast>(expr.id) {
            let to = self.meta.ty_or_error(expr.id);
            if !self.is_primitive(linked, &from) || !self.is_primitive(linked, &to) {
                self.operand_error(
                    expr.id,
                    format!(
                        "`cast` converts numbers, `bool`s, `char`s and pointers, and this \
                         value is a `{}` here",
                        from.display(self.defs)
                    ),
                );
                expr.kind = ExprKind::Error;
            }
            return;
        }
        if !self.meta.has::<ImplicitCast>(expr.id) {
            return;
        }
        if !matches!(from, Ty::ComptimeInt | Ty::ComptimeFloat) {
            return;
        }
        let to = self.meta.ty_or_error(expr.id);
        // An integer literal may become any number, a float literal only a
        // floating-point one: what inference checks of a known type, checked
        // here of one known only per copy.
        let fits = match &to {
            Ty::Deferred { .. } | Ty::Error | Ty::Never => true,
            _ if matches!(from, Ty::ComptimeInt) => self.is_numeric(linked, &to, false),
            _ => self.is_numeric(linked, &to, false) && !self.is_numeric(linked, &to, true),
        };
        if !fits {
            let what = match from {
                Ty::ComptimeInt => "an integer literal",
                _ => "a float literal",
            };
            self.operand_error(
                expr.id,
                format!(
                    "{what} cannot be a `{}` in this copy",
                    to.display(self.defs)
                ),
            );
            expr.kind = ExprKind::Error;
        }
    }

    /// Whether the bounds a `v.[m]` was assumed to meet at `at` hold for the
    /// member this copy names; each that does not is reported.
    fn bounds_met(&mut self, linked: &Linked, at: IrId) -> bool {
        let Some(DeferredBounds(bounds)) = self.meta.get::<DeferredBounds>(at) else {
            return true;
        };
        let mut met = true;
        for b in bounds {
            if mentions_member(&b.self_ty) || b.self_ty.mentions_error() {
                continue;
            }
            let builtin = self
                .defs
                .get(b.trait_def)
                .lang
                .as_ref()
                .and_then(|l| crate::sema::builtins::row_for_lang(l.as_str()))
                .is_some_and(|row| row.applies.matches(&b.self_ty));
            if builtin
                || self
                    .match_impl(linked, b.trait_def, &b.self_ty, &b.args)
                    .is_some()
            {
                continue;
            }
            met = false;
            self.operand_error(
                at,
                format!(
                    "`{}` does not implement `{}`, which this call needs",
                    b.self_ty.display(self.defs),
                    self.defs.canonical_string(b.trait_def)
                ),
            );
        }
        met
    }

    /// Check a conversion inference assumed between a `v.[m]` and another
    /// type: the two have to be the same in this copy, or an integer that
    /// widens to the other.
    fn check_coerce(&mut self, expr: &mut Expr) {
        let Some(c) = self.meta.get::<super::DeferredCoerce>(expr.id) else {
            return;
        };
        if mentions_member(&c.from) || mentions_member(&c.to) {
            return;
        }
        if c.from.mentions_error() || c.to.mentions_error() {
            return;
        }
        let same = match_ty(&[], &c.to, &c.from, &mut Subst::default());
        let ptr_sized = |t: &Ty| {
            matches!(t, Ty::Nominal { def, .. }
                if matches!(self.defs.get(*def).lang.as_ref().map(|l| l.as_str()),
                    Some("usize" | "isize")))
        };
        let widens = !ptr_sized(&c.from)
            && !ptr_sized(&c.to)
            && matches!((c.from.int_parts(), c.to.int_parts()),
                (Some(f), Some(t)) if crate::sema::ty::int_widens(f, t));
        if same || widens {
            // No conversion at all: the value as it is, which a `cast` of
            // an aggregate to itself would not be to the backend.
            if same
                && let ExprKind::Intrinsic { name, args } = &mut expr.kind
                && name.as_str() == "cast"
                && args.len() == 1
                && self.meta.has::<ImplicitCast>(expr.id)
            {
                *expr = args.remove(0);
            }
            return;
        }
        self.operand_error(
            expr.id,
            format!(
                "expected `{}`, found `{}` in this copy",
                c.to.display(self.defs),
                c.from.display(self.defs)
            ),
        );
        expr.kind = ExprKind::Error;
    }

    fn operand_error(&mut self, at: IrId, message: String) {
        let mut d = Diagnostic::error(message);
        if let Some(span) = self.meta.span(at) {
            d = d.with_primary(span, "here");
        }
        // Which instantiation it is, since the line is the same in all of them.
        if let Some(name) = &self.current {
            d = d.with_note(format!("in `{name}`"));
        }
        self.out.push(d);
    }
}

/// The members of a struct, a tuple or an enum, as the concrete types an
/// instantiation gives them, in declaration order — the order `Member.index`
/// counts in.
fn member_types(linked: &Linked, meta: &Meta, ty: &Ty) -> Vec<(String, Ty)> {
    match ty {
        Ty::Tuple(elems) => elems
            .iter()
            .enumerate()
            .map(|(i, t)| (i.to_string(), t.clone()))
            .collect(),
        Ty::Nominal { def, args } => {
            let Some(t) = linked.ty(*def) else {
                return Vec::new();
            };
            // A `distinct` has one member at index 0, its representation — the
            // one a `member_dyn` over it reaches, since the description lists
            // no members to select it by.
            //
            // An enum's are **every variant's payload, flattened in variant
            // order**. Which variant a value holds is a run-time question, so a
            // `member_dyn` over one must be able to reach any of them, and the
            // flattening is the order `Variant.payload`'s `index` counts in
            // (`core/reflect`).
            let members: Vec<(String, IrId)> = match &t.kind {
                super::TypeDefKind::Struct { members } => {
                    members.iter().map(|m| (m.name.to_string(), m.id)).collect()
                }
                super::TypeDefKind::Distinct { repr } => {
                    vec![(repr.name.to_string(), repr.id)]
                }
                super::TypeDefKind::Enum { variants } => variants
                    .iter()
                    .flat_map(|v| {
                        v.members
                            .iter()
                            .map(move |m| (format!("{}.{}", v.name, m.name), m.id))
                    })
                    .collect(),
                _ => return Vec::new(),
            };
            let mut subst = Subst::default();
            if let Some(Ty::Nominal { args: params, .. }) = meta.ty(t.id) {
                for (p, a) in params.iter().zip(args) {
                    if let Ty::Nominal { def: pd, args } = p
                        && args.is_empty()
                    {
                        subst.tys.insert(*pd, a.clone());
                    }
                }
            }
            members
                .into_iter()
                .map(|(name, id)| (name, subst_ty(&subst, &meta.ty_or_error(id))))
                .collect()
        }
        _ => Vec::new(),
    }
}

/// The id of a call's callee expression, which is where its instantiated
/// signature was stamped.
fn call_callee_id(e: &Expr) -> Option<IrId> {
    match &e.kind {
        ExprKind::Call { callee, .. } => Some(callee.id),
        _ => None,
    }
}

/// The value type behind any number of pointers.
fn strip_ptr(ty: &Ty) -> Ty {
    match ty {
        Ty::Ptr { inner, .. } => strip_ptr(inner),
        other => other.clone(),
    }
}

/// The trait a `*dyn Trait` coercion erased to, read off the node's own type.
fn dyn_trait(meta: &Meta, id: IrId) -> Option<DefId> {
    match meta.ty(id)? {
        Ty::Ptr { inner, .. } => match *inner {
            Ty::Dyn { def: d, .. } => Some(d),
            _ => None,
        },
        Ty::Dyn { def: d, .. } => Some(d),
        _ => None,
    }
}

/// The name a dump, a diagnostic or a profile shows (`core.Vec.<i32>.push`).
///
/// The arguments are placed where they were written: the enclosing impl's on
/// the type the impl is for, the function's own on the function. That is the
/// same split the symbol is built from, and the reason is the same — a reader
/// looking at `core.Vec.<i32>.push` should see the thing they wrote.
fn display_name(
    defs: &DefTable,
    origin: DefId,
    args: &[GenericArg],
    own: usize,
    qual: Option<&Ty>,
) -> String {
    let render = |args: &[GenericArg]| {
        let inner: Vec<String> = args
            .iter()
            .map(|a| match a {
                GenericArg::Ty(t) => t.display(defs),
                GenericArg::Const(k) => k.display(defs),
                GenericArg::Trait(t) => defs.get(*t).name.to_string(),
            })
            .collect();
        format!(".<{}>", inner.join(", "))
    };
    let d = defs.get(origin);
    let path: Vec<String> = if d.canonical.is_empty() {
        vec![d.name.to_string()]
    } else {
        d.canonical.iter().map(|s| s.to_string()).collect()
    };
    let own = own.min(args.len());
    let (own_args, inherited) = args.split_at(own);

    let mut out = String::new();
    for (i, seg) in path.iter().enumerate() {
        if i > 0 {
            out.push('.');
        }
        // `Vec3.<as Conv.<i32>>.to` — the pseudo-segment says which impl this
        // member came from, in the same angle-bracketed style the IR dump
        // already uses for `core.<impl []T>.len`. Two frames both labelled
        // `Vec3.to` would be a worse dump than a longer one.
        if i + 1 == path.len()
            && let Some(t) = qual.filter(|_| path.len() >= 2)
        {
            out.push_str(&format!("<as {}>.", t.display(defs)));
        }
        out.push_str(seg);
        if i + 2 == path.len() && !inherited.is_empty() {
            out.push_str(&render(inherited));
        }
    }
    if !own_args.is_empty() {
        out.push_str(&render(own_args));
    }
    // Nowhere to hang the impl's arguments — a one-component path — so they
    // join the function's rather than vanish.
    if !inherited.is_empty() && path.len() < 2 {
        out.push_str(&render(inherited));
    }
    out
}

// ===< Substitution, and matching >===

/// A binding of generic parameters to what they stand for.
#[derive(Debug, Clone, Default)]
pub(crate) struct Subst {
    pub(crate) tys: HashMap<DefId, Ty>,
    pub(crate) consts: HashMap<DefId, Const>,
    /// What each `<trait Tr>` parameter stands for.
    pub(crate) traits: HashMap<DefId, DefId>,
    /// What each type known only per copy means here (see [`Ty::Deferred`]):
    /// the loop variable (`None` for a value of a generic parameter's own
    /// type), the concrete type it selects a member of (or is), the steps the
    /// body took from there, and the concrete type they reach.
    pub(crate) members: Vec<(Option<DefId>, Ty, Vec<MemberStep>, Ty)>,
}

/// The trait `def` stands for under `subst`: what a `<trait Tr>` parameter
/// was bound to, or `def` itself.
pub(crate) fn subst_trait(subst: &Subst, def: DefId) -> DefId {
    subst
        .traits
        .get(&def)
        .copied()
        .or_else(|| trait_of_arg(subst.tys.get(&def)?))
        .unwrap_or(def)
}

/// The trait a type's `<trait Tr>` argument names: it stands in the type's
/// arguments (and in a substitution's types) as the trait's own nominal.
pub(crate) fn trait_of_arg(ty: &Ty) -> Option<DefId> {
    match ty {
        Ty::Nominal { def, args } if args.is_empty() => Some(*def),
        _ => None,
    }
}

/// `path` with the generic arguments its method calls wrote substituted.
fn subst_path(subst: &Subst, path: &[MemberStep]) -> Vec<MemberStep> {
    path.iter()
        .map(|step| match step {
            MemberStep::Method(name, targs) if !targs.is_empty() => MemberStep::Method(
                name.clone(),
                targs.iter().map(|t| subst_ty(subst, t)).collect(),
            ),
            other => other.clone(),
        })
        .collect()
}

/// Replace every generic parameter in `ty` by what `subst` binds it to.
///
/// A parameter this substitution says nothing about is left alone rather than
/// erased: a nested generic's parameters travel through here untouched on their
/// way to their own instantiation.
pub(crate) fn subst_ty(subst: &Subst, ty: &Ty) -> Ty {
    match ty {
        Ty::Nominal { def, args } if args.is_empty() => {
            subst.tys.get(def).cloned().unwrap_or_else(|| ty.clone())
        }
        Ty::Nominal { def, args } => Ty::Nominal {
            def: *def,
            args: args.iter().map(|a| subst_ty(subst, a)).collect(),
        },
        Ty::Int { signed, width } => Ty::Int {
            signed: *signed,
            width: subst_const(subst, width),
        },
        Ty::Ptr { mutable, inner } => Ty::Ptr {
            mutable: *mutable,
            inner: Box::new(subst_ty(subst, inner)),
        },
        Ty::Slice { mutable, inner } => Ty::Slice {
            mutable: *mutable,
            inner: Box::new(subst_ty(subst, inner)),
        },
        Ty::Array {
            len,
            mutable,
            inner,
        } => Ty::Array {
            len: subst_const(subst, len),
            mutable: *mutable,
            inner: Box::new(subst_ty(subst, inner)),
        },
        Ty::Tuple(elems) => Ty::tuple(elems.iter().map(|e| subst_ty(subst, e)).collect()),
        Ty::Spread(inner) => Ty::Spread(Box::new(subst_ty(subst, inner))),
        Ty::Deferred { base, member, path } => {
            let substituted = subst_ty(subst, base);
            let path = &subst_path(subst, path);
            // A value of a generic parameter's type is that type, once this
            // substitution says what it is.
            if member.is_none() && path.is_empty() && substituted != **base {
                return substituted;
            }
            match subst
                .members
                .iter()
                .find(|(p, b, s, _)| p == member && *b == substituted && s == path)
            {
                Some((_, _, _, found)) => found.clone(),
                None => Ty::Deferred {
                    base: Box::new(substituted),
                    member: *member,
                    path: path.clone(),
                },
            }
        }
        Ty::Dyn { def, assoc } => Ty::Dyn {
            def: subst_trait(subst, *def),
            assoc: assoc
                .iter()
                .map(|(n, t)| (n.clone(), (|e| subst_ty(subst, e))(t)))
                .collect(),
        },
        Ty::Func { params, ret, c } => Ty::Func {
            c: *c,
            params: params.iter().map(|p| subst_ty(subst, p)).collect(),
            ret: Box::new(subst_ty(subst, ret)),
        },
        other => other.clone(),
    }
}

pub(crate) fn subst_const(subst: &Subst, k: &Const) -> Const {
    match k {
        Const::Param(d) => subst.consts.get(d).cloned().unwrap_or_else(|| k.clone()),
        _ => k.clone(),
    }
}

/// Match `pattern` — an impl's target, whose holes are the defs in `holes` —
/// against the concrete `ty`, recording what each hole must be.
///
/// This is one-way on purpose. Inference unifies, because there both sides may
/// have unknowns; here the right-hand side is a type the program settled on and
/// the only question is what the impl's generics would have to be for it to
/// apply. A hole that is asked to be two different things makes the match fail,
/// which is what keeps `impl <T> Pair.<T, T>` from matching `Pair.<i32, f64>`.
fn match_ty(holes: &[DefId], pattern: &Ty, ty: &Ty, out: &mut Subst) -> bool {
    if let Ty::Nominal { def, args } = pattern
        && args.is_empty()
        && holes.contains(def)
    {
        return match out.tys.get(def) {
            Some(prev) => prev == ty,
            None => {
                out.tys.insert(*def, ty.clone());
                true
            }
        };
    }
    match (pattern, ty) {
        (Ty::Nominal { def: a, args: xs }, Ty::Nominal { def: b, args: ys }) => {
            a == b
                && xs.len() == ys.len()
                && xs.iter().zip(ys).all(|(x, y)| match_ty(holes, x, y, out))
        }
        (
            Ty::Int {
                signed: a,
                width: x,
            },
            Ty::Int {
                signed: b,
                width: y,
            },
        ) => a == b && match_const(holes, x, y, out),
        (
            Ty::Ptr {
                mutable: a,
                inner: x,
            },
            Ty::Ptr {
                mutable: b,
                inner: y,
            },
        )
        | (
            Ty::Slice {
                mutable: a,
                inner: x,
            },
            Ty::Slice {
                mutable: b,
                inner: y,
            },
        ) => a == b && match_ty(holes, x, y, out),
        (
            Ty::Array {
                len: n,
                mutable: a,
                inner: x,
            },
            Ty::Array {
                len: m,
                mutable: b,
                inner: y,
            },
        ) => a == b && match_const(holes, n, m, out) && match_ty(holes, x, y, out),
        (Ty::Tuple(xs), Ty::Tuple(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| match_ty(holes, x, y, out))
        }
        (
            Ty::Func {
                params: xs,
                ret: rx,
                c: cx,
            },
            Ty::Func {
                params: ys,
                ret: ry,
                c: cy,
            },
        ) => {
            cx == cy
                && xs.len() == ys.len()
                && xs.iter().zip(ys).all(|(x, y)| match_ty(holes, x, y, out))
                && match_ty(holes, rx, ry, out)
        }
        (a, b) => a == b,
    }
}

fn match_const(holes: &[DefId], pattern: &Const, k: &Const, out: &mut Subst) -> bool {
    if let Const::Param(d) = pattern
        && holes.contains(d)
    {
        return match out.consts.get(d) {
            Some(prev) => prev == k,
            None => {
                out.consts.insert(*d, k.clone());
                true
            }
        };
    }
    // A width written as `int.<32>` and one written `i32` are the same type
    // (§3.1), and both normalize to a bare width — so comparing the numbers is
    // comparing the types, with no target consulted.
    match (pattern.value(), k.value()) {
        (Some(a), Some(b)) => a == b,
        _ => pattern == k,
    }
}

// ===< Deciding a `comptime` branch >===

/// Replaces each [`ComptimeBranch`] with the branch it chooses, and each
/// [`ComptimeLoop`] with its copies (see [`Mono::decide_comptime`]).
struct Decider<'a, 'b> {
    meta: &'a Meta,
    defs: &'b DefTable,
    linked: &'b Linked,
    layouts: &'b super::layout::Layouts<'b>,
    eval: super::const_eval::ConstEval<'b>,
    out: &'a mut Vec<Diagnostic>,
    per_copy: &'a mut HashSet<IrId>,
    /// Methods and associated types of a copy's concrete member types.
    lookup: &'b dyn PerCopy,
    /// The instantiation being decided, which a diagnostic names.
    current: Option<String>,
    /// Whether a copy reached through its member (see [`Fixer`]).
    fixes: bool,
}

/// What a copy of a `comptime for` over members asks about the concrete type
/// of a step from its member: a method of it, an associated type of it (see
/// [`Ty::Deferred`]).
trait PerCopy {
    /// The method `name` a call on `recv` finds; with `only`, the method of
    /// that trait's impl alone, as indexing finds `Index.index`.
    fn method_of(
        &self,
        linked: &Linked,
        recv: &Ty,
        name: &Symbol,
        only: Option<DefId>,
    ) -> Result<FoundMethod, String>;
    fn method(&self, linked: &Linked, recv: &Ty, name: &Symbol) -> Result<FoundMethod, String> {
        self.method_of(linked, recv, name, None)
    }
    fn assoc(&self, linked: &Linked, base: &Ty, trait_def: DefId, name: &Symbol) -> Option<Ty>;
    /// `usize`, which a built-in sequence is indexed by.
    fn usize_ty(&self) -> Option<Ty>;
    /// The `#lang` type `name` (`isize`, which an untyped integer defaults to).
    fn lang_ty(&self, name: &str) -> Option<Ty> {
        self.lang_def(name).map(|def| Ty::Nominal {
            def,
            args: Vec::new(),
        })
    }
    /// The `#lang` item `name` (the trait `index`, the type `isize`).
    fn lang_def(&self, name: &str) -> Option<DefId>;
    /// The value parameters of the function `def` (`self` left out): their
    /// names and defaults, which a call binds its arguments by.
    fn value_params(&self, def: DefId) -> Option<Vec<crate::sema::decl::Param>>;
}

/// A method a copy found on its member's concrete type (see [`PerCopy`]).
struct FoundMethod {
    /// The function called: an inherent method, or the trait's declaration
    /// when `trait_def` says it is reached through an impl.
    target: DefId,
    /// The trait whose impl supplies it, when it is a trait's method.
    trait_def: Option<DefId>,
    /// An inherent method's generic arguments (its impl's).
    args: Vec<GenericArg>,
    /// Its signature at this receiver.
    sig: Ty,
    /// The intrinsic it is, for an `#intrinsic` method (`[]T.len`): there
    /// is no function to call, and the call lowers to the intrinsic.
    intrinsic: Option<Symbol>,
    /// The representation it was found on, for a method a `distinct` type
    /// inherits (§2.4): the receiver is reinterpreted as that first.
    repr: Option<Ty>,
    /// Its own generic parameters (beyond its impl's), as `sig` names them.
    own: Vec<DefId>,
    /// The function whose parameters' names and defaults a call binds its
    /// arguments by: the impl's method for a trait's.
    params_of: DefId,
}

impl PerCopy for Mono<'_> {
    /// `name` on a value of type `recv` (through any pointers), the way a
    /// method call finds it: an inherent method first, then the method of the
    /// one trait that declares it and that the type implements.
    fn method_of(
        &self,
        linked: &Linked,
        recv: &Ty,
        name: &Symbol,
        only: Option<DefId>,
    ) -> Result<FoundMethod, String> {
        let ty = strip_ptrs(recv);
        let shown = ty.display(self.defs);
        // A trait object (of a `<trait Tr>` parameter's trait, substituted):
        // the trait's own method, called through the vtable.
        if let Ty::Dyn { def, .. } = &ty
            && only.is_none()
        {
            let t = self.defs.resolve_alias(*def);
            let decl = self
                .defs
                .get(t)
                .ns
                .members
                .get(name)
                .copied()
                .filter(|&d| self.defs.get(d).kind == DefKind::Func)
                .ok_or_else(|| format!("`{shown}` has no method `{name}`"))?;
            let declared = linked
                .get(decl)
                .and_then(|f| self.meta.ty(f.id))
                .or_else(|| match self.decls.get(&decl) {
                    Some(crate::sema::decl::Decl::Func(f)) => f.sig.clone(),
                    _ => None,
                })
                .ok_or_else(|| format!("`{shown}` has no method `{name}`"))?;
            if self.own_count(linked, decl) > 0 {
                return Err(format!(
                    "`{shown}.{name}` is generic over more than its receiver, so it cannot \
                     be called on a trait object"
                ));
            }
            let mut subst = Subst::default();
            subst.tys.insert(t, ty.clone());
            return Ok(FoundMethod {
                target: decl,
                trait_def: Some(t),
                args: Vec::new(),
                sig: subst_ty(&subst, &declared),
                intrinsic: None,
                repr: None,
                own: Vec::new(),
                params_of: decl,
            });
        }
        for (i, imp) in self.impls.impls.iter().enumerate() {
            if imp.trait_def.is_some() || only.is_some() {
                continue;
            }
            let Some(&m) = imp.members.get(name) else {
                continue;
            };
            let Some(target) = self.targets.get(i) else {
                continue;
            };
            let mut bindings = Subst::default();
            if self.defs.get(m).kind != DefKind::Func
                || !match_ty(&imp.generics, &target.self_ty, &ty, &mut bindings)
            {
                continue;
            }
            let generics = self.generics_of(linked, m);
            let own = generics[..self.own_count(linked, m).min(generics.len())].to_vec();
            let intrinsic = self.defs.get(m).intrinsic_tag();
            // An intrinsic has no body, so no function to read the type off:
            // its declaration has it.
            let declared = match linked.get(m).and_then(|f| self.meta.ty(f.id)) {
                Some(t) => t,
                None => match self.decls.get(&m) {
                    Some(crate::sema::decl::Decl::Func(f)) if intrinsic.is_some() => match &f.sig {
                        Some(t) => t.clone(),
                        None => continue,
                    },
                    _ => continue,
                },
            };
            return Ok(FoundMethod {
                target: m,
                trait_def: None,
                args: if intrinsic.is_some() {
                    Vec::new()
                } else {
                    self.inherited_args(linked, m, &bindings)
                },
                sig: subst_ty(&bindings, &declared),
                intrinsic,
                repr: None,
                own,
                params_of: m,
            });
        }
        let mut found: Vec<(DefId, DefId)> = Vec::new();
        let mut seen: Vec<DefId> = Vec::new();
        for imp in &self.impls.impls {
            let Some(t) = imp.trait_def else { continue };
            let t = self.defs.resolve_alias(t);
            if seen.contains(&t) || only.is_some_and(|o| o != t) {
                continue;
            }
            seen.push(t);
            let Some(&decl) = self.defs.get(t).ns.members.get(name) else {
                continue;
            };
            if self.defs.get(decl).kind == DefKind::Func
                && self.match_impl(linked, t, &ty, &[]).is_some()
            {
                found.push((t, decl));
            }
        }
        let (t, decl) = match found.as_slice() {
            // A `distinct` type inherits the methods of the type it is
            // distinct from (§2.4), last, as a method call finds them.
            [] => {
                let distinct = matches!(&ty, Ty::Nominal { def, .. }
                    if matches!(linked.ty(*def).map(|t| &t.kind),
                        Some(super::TypeDefKind::Distinct { .. })));
                let repr = member_types(linked, self.meta, &ty)
                    .first()
                    .map(|(_, r)| r.clone());
                if let (true, Some(repr), None) = (distinct, repr, only) {
                    let mut found = self
                        .method(linked, &repr, name)
                        .map_err(|_| format!("`{shown}` has no method `{name}`"))?;
                    // An inherited method's `Self` is the distinct type
                    // (§2.4): what it takes besides the receiver, and what it
                    // returns, are the caller's view, as a call outside a
                    // copy has them (`Inferer::infer_method_call_rebound`).
                    // The receiver stays the representation it is cast to.
                    if let Ty::Func { params, ret, c } = &found.sig {
                        let rebind = |t: &Ty| crate::sema::infer::rebind_ty(t, &repr, &ty);
                        let params = params
                            .iter()
                            .enumerate()
                            .map(|(i, p)| if i == 0 { p.clone() } else { rebind(p) })
                            .collect();
                        found.sig = Ty::Func {
                            params,
                            ret: Box::new(rebind(ret)),
                            c: *c,
                        };
                    }
                    found.repr.get_or_insert(repr);
                    return Ok(found);
                }
                return Err(format!("`{shown}` has no method `{name}`"));
            }
            [one] => *one,
            several
                if several
                    .iter()
                    .filter(|(t, _)| self.passed_traits.contains(t))
                    .count()
                    == 1 =>
            {
                *several
                    .iter()
                    .find(|(t, _)| self.passed_traits.contains(t))
                    .unwrap()
            }
            _ => {
                return Err(format!(
                    "`{shown}` has a method `{name}` from several traits: call it as \
                     `Trait.{name}(v)`"
                ));
            }
        };
        let Some((target, targs)) = self.select(linked, t, decl, &ty, &[], &[]) else {
            return Err(format!("`{shown}` has no method `{name}`"));
        };
        let Some(declared) = linked.get(target).and_then(|f| self.meta.ty(f.id)) else {
            return Err(format!("`{shown}` has no method `{name}`"));
        };
        // `select` was given no arguments of the method's own, so what it
        // returned is the impl's half alone (see [`Generics::own`]).
        let generics = self.generics_of(linked, target);
        let own = self.own_count(linked, target).min(generics.len());
        let mut subst = Subst::default();
        for (p, a) in generics[own..].iter().zip(&targs) {
            match a {
                GenericArg::Ty(x) => {
                    subst.tys.insert(*p, x.clone());
                }
                GenericArg::Const(k) => {
                    subst.consts.insert(*p, k.clone());
                }
                GenericArg::Trait(t) => {
                    subst.traits.insert(*p, *t);
                }
            }
        }
        // A default body is written against the trait's own `Self`.
        if self.default_body_of(target).is_some() {
            subst.tys.insert(t, ty.clone());
        }
        Ok(FoundMethod {
            target: decl,
            trait_def: Some(t),
            args: Vec::new(),
            sig: subst_ty(&subst, &declared),
            intrinsic: None,
            repr: None,
            own: generics[..own].to_vec(),
            params_of: target,
        })
    }

    fn assoc(&self, linked: &Linked, base: &Ty, trait_def: DefId, name: &Symbol) -> Option<Ty> {
        self.project(linked, base, trait_def, name)
    }

    fn usize_ty(&self) -> Option<Ty> {
        self.lang.get("usize").map(|&def| Ty::Nominal {
            def,
            args: Vec::new(),
        })
    }

    fn lang_def(&self, name: &str) -> Option<DefId> {
        self.lang.get(name).copied()
    }

    fn value_params(&self, def: DefId) -> Option<Vec<crate::sema::decl::Param>> {
        match self.decls.get(&def)? {
            crate::sema::decl::Decl::Func(f) => Some(f.params.clone()),
            _ => None,
        }
    }
}

/// `ty` with a method's own generic parameters `own` replaced by the
/// arguments `targs` a call wrote for them, when it wrote one for each.
fn subst_own(own: &[DefId], targs: &[Ty], ty: &Ty) -> Ty {
    if own.is_empty() || own.len() != targs.len() {
        return ty.clone();
    }
    let mut subst = Subst::default();
    for (p, a) in own.iter().zip(targs) {
        subst.tys.insert(*p, a.clone());
    }
    subst_ty(&subst, ty)
}

/// Whether `ty` names any of the generic parameters `params`.
fn mentions_any(ty: &Ty, params: &[DefId]) -> bool {
    if params.is_empty() {
        return false;
    }
    let mut subst = Subst::default();
    for p in params {
        subst.tys.insert(*p, Ty::Error);
    }
    !ty.mentions_error() && subst_ty(&subst, ty).mentions_error()
}

/// `ty` with every pointer it is behind taken off: what a field access or a
/// method call on it reaches through auto-deref.
fn strip_ptrs(ty: &Ty) -> Ty {
    match ty {
        Ty::Ptr { inner, .. } => strip_ptrs(inner),
        _ => ty.clone(),
    }
}

impl Decider<'_, '_> {
    fn decide(&mut self, expr: &mut Expr) {
        // What replaces the form is no longer one: it gets an id of its own.
        let marked = expr.id;
        expr.id = self.fresh(marked, self.meta.ty(marked));
        let kind = std::mem::replace(&mut expr.kind, ExprKind::Error);
        expr.kind = match kind {
            ExprKind::If { cond, then, els } => match self.eval.eval(&cond) {
                Ok(ConstValue::Bool(true)) => ExprKind::Block(then),
                Ok(ConstValue::Bool(false)) => {
                    ExprKind::Block(els.unwrap_or_else(|| self.empty(expr.id)))
                }
                Ok(other) => {
                    self.error(
                        cond.id,
                        format!(
                            "a `comptime if` condition is a `bool`, found `{}`",
                            other.display()
                        ),
                    );
                    ExprKind::Error
                }
                Err(e) => {
                    if !e.reported {
                        self.out.push(
                            e.to_diagnostic(self.meta, "the condition of this `comptime if`"),
                        );
                    }
                    ExprKind::Error
                }
            },
            ExprKind::Match { scrutinee, arms } => match self.eval.eval(&scrutinee) {
                Ok(value) => match arms
                    .into_iter()
                    .find(|a| self.eval.matches(&a.pattern, &value))
                {
                    Some(arm) => {
                        // What the arm binds — the scrutinee, or a variant's
                        // payload — is a `const` parameter of the arm, and in
                        // this copy the value it matched: substituted wherever
                        // it is read and in every type that mentions it.
                        let mut binds = Vec::new();
                        self.constants(&arm.pattern, &value, &mut binds);
                        let mut body = arm.body;
                        if !binds.is_empty() {
                            let mut subst = Subst::default();
                            for (def, v, ty) in binds {
                                subst.consts.insert(def, Const::known(ty, v));
                            }
                            let mut cloner = Cloner {
                                meta: self.meta,
                                subst: &subst,
                                assoc: HashMap::new(),
                                picked: Vec::new(),
                            };
                            cloner.visit_expr(&mut body);
                            self.per_copy.extend(cloner.picked);
                        }
                        let ty = self.meta.ty(body.id);
                        ExprKind::Block(Block {
                            id: self.fresh(arm.id, ty),
                            stmts: Vec::new(),
                            tail: Some(Box::new(body)),
                        })
                    }
                    None => {
                        self.error(
                            scrutinee.id,
                            format!(
                                "no arm of this `comptime match` matches `{}`",
                                value.display()
                            ),
                        );
                        ExprKind::Error
                    }
                },
                Err(e) => {
                    if !e.reported {
                        self.out
                            .push(e.to_diagnostic(self.meta, "the value of this `comptime match`"));
                    }
                    ExprKind::Error
                }
            },
            other => other,
        };
        // The value the copy keeps left the form as its generic type (see
        // `Inferer::leave_per_copy`), which the code around it was typed
        // against: in this copy it has to be that type.
        if let ExprKind::Block(b) = &expr.kind
            && let (Some(want), Some(got)) = (self.meta.ty(marked), self.meta.ty(b.id))
            // A branch that returns from the function has no value to leave.
            && !matches!(got, Ty::Never | Ty::Error | Ty::Void)
            && !matches!(want, Ty::Void)
            && !want.mentions_error()
            && !got.mentions_error()
            && !mentions_member(&want)
            && !mentions_member(&got)
            && !same_or_weaker(&got, &want)
        {
            let at = b.tail.as_ref().map_or(b.id, |t| t.id);
            let message = format!(
                "this value is a `{}` in this copy, but it leaves the `comptime` form as a `{}`",
                got.display(self.defs),
                want.display(self.defs)
            );
            self.copy_error(at, message);
            expr.kind = ExprKind::Error;
        }
    }

    /// Replace a [`ComptimeLoop`] with one copy of its body per value of its
    /// sequence, each with the loop variable `param` substituted by its value.
    ///
    /// A copy is a [`Cloner`] pass over the body, the one that made `func` an
    /// instantiation: fresh ids, and `param` — a `const` parameter of the body —
    /// replaced by the value wherever it is read and in every type that mentions
    /// it (`[i]u8`, `f.<i>()`). The forms inside the copies are decided by the
    /// walk that follows, each with its own value in place.
    fn unroll(&mut self, expr: &mut Expr, param: DefId) {
        let marked = expr.id;
        expr.id = self.fresh(marked, Some(Ty::Void));
        let ExprKind::If { cond, then, .. } = std::mem::replace(&mut expr.kind, ExprKind::Error)
        else {
            return;
        };
        let elem = match self.meta.ty(cond.id) {
            Some(Ty::Nominal { args, .. }) if args.len() == 1 => args[0].clone(),
            Some(Ty::Array { inner, .. } | Ty::Slice { inner, .. }) => *inner,
            _ => Ty::Error,
        };
        let values = match self.eval.eval(&cond) {
            Ok(v) => match sequence(v) {
                Ok(values) => values,
                Err(why) => {
                    self.error(cond.id, why);
                    return;
                }
            },
            Err(e) => {
                if !e.reported {
                    self.out
                        .push(e.to_diagnostic(self.meta, "the sequence of this `comptime for`"));
                }
                return;
            }
        };
        // The types whose member a `v.[m]` in the body reads, all concrete now
        // that the function is an instantiation.
        let mut bases = Vec::new();
        MemberBases {
            meta: self.meta,
            param: Some(param),
            out: &mut bases,
        }
        .visit_block_ref(&then);
        let mut stmts = Vec::with_capacity(values.len());
        for (i, value) in values.into_iter().enumerate() {
            // A member is selected by its name, which the description holds.
            let name = member_name(&value).unwrap_or_else(|| i.to_string());
            let mut subst = Subst::default();
            for (base, path) in &bases {
                // A step the member's type does not have is reported where it
                // is taken (see `Fixer`); its type is an error until then.
                match self.member_path(base, &name, path) {
                    Some(t) => subst
                        .members
                        .push((Some(param), base.clone(), path.clone(), t)),
                    None if !path.is_empty() => {
                        subst
                            .members
                            .push((Some(param), base.clone(), path.clone(), Ty::Error))
                    }
                    None => {}
                }
            }
            subst
                .consts
                .insert(param, Const::known(elem.clone(), value));
            let mut copy = then.clone();
            let mut cloner = Cloner {
                meta: self.meta,
                subst: &subst,
                assoc: HashMap::new(),
                picked: Vec::new(),
            };
            cloner.visit_block(&mut copy);
            self.per_copy.extend(cloner.picked);
            if !bases.is_empty() {
                self.pick(&mut copy, param, &name);
                self.fixes = true;
            }
            stmts.push(super::Stmt {
                id: self.fresh(marked, None),
                kind: super::StmtKind::Expr(Expr {
                    id: self.fresh(marked, Some(Ty::Void)),
                    kind: ExprKind::Block(copy),
                }),
            });
        }
        expr.kind = ExprKind::Block(Block {
            id: self.fresh(marked, Some(Ty::Void)),
            stmts,
            tail: None,
        });
    }

    /// The names `pattern` binds, each with the part of `value` it matched
    /// and its type: a name, a variant's payload, the alternative of an `|`
    /// that matched.
    fn constants(
        &mut self,
        pattern: &Pattern,
        value: &ConstValue,
        out: &mut Vec<(DefId, ConstValue, Ty)>,
    ) {
        match (&pattern.kind, value) {
            (PatternKind::Binding { def, .. }, _) => {
                out.push((*def, value.clone(), self.meta.ty_or_error(pattern.id)));
            }
            (PatternKind::Variant { sub, .. }, ConstValue::Variant { payload, .. }) => {
                for (p, v) in sub.iter().zip(payload) {
                    self.constants(p, v, out);
                }
            }
            (PatternKind::Or(alts), _) => {
                if let Some(p) = alts.iter().find(|p| self.eval.matches(p, value)) {
                    self.constants(p, value, out);
                }
            }
            _ => {}
        }
    }

    /// The member of `base` named `name`: its name as a field, its def, and
    /// its type. `None` when `base` is not a struct or tuple with one.
    fn member_of(&self, base: &Ty, name: &str) -> Option<(Symbol, Option<DefId>, Ty)> {
        member_of(self.linked, self.layouts, base, name)
    }

    /// The type the body reached from the member `name` of `base` through
    /// `path`, in one copy: `None` when the member or a step is not there.
    fn member_path(&self, base: &Ty, name: &str, path: &[MemberStep]) -> Option<Ty> {
        let (_, _, ty) = self.member_of(base, name)?;
        walk_steps(self.linked, self.layouts, self.lookup, ty, path)
    }

    /// Name the member every `v.[m]` of the loop over `param` reads in one copy
    /// of its body: the field `name`, or the tuple position it spells.
    fn pick(&mut self, copy: &mut Block, param: DefId, name: &str) {
        let mut picker = Picker {
            decider: self,
            param,
            name,
        };
        picker.visit_block(copy);
    }

    /// The `else` an `if` without one has: nothing, of type `void`.
    fn empty(&self, at: IrId) -> Block {
        Block {
            id: self.fresh(at, Some(Ty::Void)),
            stmts: Vec::new(),
            tail: None,
        }
    }

    fn fresh(&self, like: IrId, ty: Option<Ty>) -> IrId {
        let id = self.meta.fresh();
        if let Some(span) = self.meta.span(like) {
            self.meta.set_span(id, span);
        }
        if let Some(ty) = ty {
            self.meta.set_ty(id, ty);
        }
        id
    }

    fn error(&mut self, at: IrId, message: String) {
        let mut d = Diagnostic::error(message);
        if let Some(span) = self.meta.span(at) {
            d = d.with_primary(span, "decided here");
        }
        if let Some(name) = &self.current {
            d = d.with_note(format!("in `{name}`"));
        }
        self.out.push(d);
    }

    /// A diagnostic about what one copy of a `comptime for` does with its
    /// member, naming the instantiation, since the line is the same in all.
    fn copy_error(&mut self, at: IrId, message: String) {
        let mut d = Diagnostic::error(message);
        if let Some(span) = self.meta.span(at) {
            d = d.with_primary(span, "here");
        }
        if let Some(name) = &self.current {
            d = d.with_note(format!("in `{name}`"));
        }
        self.out.push(d);
    }
}

/// Resolves the field accesses and method calls on values reached from a
/// copy's member (see [`MemberField`], [`MemberCall`]), once every copy is
/// made and every `comptime` branch decided. Inner first, so a step sees its
/// base already resolved.
struct Fixer<'d, 'a, 'b> {
    decider: &'d mut Decider<'a, 'b>,
}

impl VisitorMut for Fixer<'_, '_, '_> {
    fn visit_expr(&mut self, expr: &mut Expr) {
        walk_expr_mut(self, expr);
        let meta = self.decider.meta;
        if meta.has::<MemberField>(expr.id) {
            self.field(expr);
        } else if let Some(call) = meta.get::<MemberCall>(expr.id) {
            if !self.builtin_index(expr, &call.name) {
                self.call(expr, &call);
            }
        }
    }
}

impl Fixer<'_, '_, '_> {
    fn ty(&self, id: IrId) -> Ty {
        self.decider.meta.ty_or_error(id)
    }

    /// Wrap `e` in a node of type `ty`.
    fn wrap(&self, e: Expr, ty: Ty, kind: impl FnOnce(Box<Expr>) -> ExprKind) -> Expr {
        let id = self.decider.fresh(e.id, Some(ty));
        Expr {
            id,
            kind: kind(Box::new(e)),
        }
    }

    /// `e`, dereferenced until it is not a pointer.
    fn deref_all(&self, mut e: Expr) -> Expr {
        while let Ty::Ptr { inner, .. } = self.ty(e.id) {
            e = self.wrap(e, *inner, |base| ExprKind::Deref { base });
        }
        e
    }

    /// `base.name` on the concrete type `base` has in this copy.
    fn field(&mut self, expr: &mut Expr) {
        let ExprKind::Field { base, name, .. } = &mut expr.kind else {
            return;
        };
        let bty = self.ty(base.id);
        if mentions_member(&bty) {
            return;
        }
        if bty.mentions_error() {
            expr.kind = ExprKind::Error;
            return;
        }
        let name = name.clone();
        let placeholder = Box::new(Expr {
            id: expr.id,
            kind: ExprKind::Error,
        });
        let base = self.deref_all(*std::mem::replace(base, placeholder));
        let bty = self.ty(base.id);
        let Some((field, def, _)) = self.decider.member_of(&bty, name.as_str()) else {
            let shown = bty.display(self.decider.defs);
            self.decider
                .copy_error(expr.id, format!("`{shown}` has no field `{name}`"));
            expr.kind = ExprKind::Error;
            return;
        };
        let base = Box::new(base);
        expr.kind = match (&bty, field.as_str().parse::<u64>()) {
            (Ty::Tuple(_), Ok(index)) => ExprKind::TupleIndex { base, index },
            _ => ExprKind::Field {
                base,
                name: field,
                def,
            },
        };
    }

    /// `v[i]` (see `sema::lower::lower_member_index`) whose value is an array
    /// or a slice in this copy, behind any pointers: the address of element
    /// `i`, as lowering makes it of a sequence it knows. Whether it was one.
    fn builtin_index(&mut self, expr: &mut Expr, name: &Symbol) -> bool {
        if !matches!(name.as_str(), "index" | "index_mut") {
            return false;
        }
        let ExprKind::Call { args, .. } = &mut expr.kind else {
            return false;
        };
        if args.len() != 2 {
            return false;
        }
        let recv_ty = self.ty(args[0].id);
        if mentions_member(&recv_ty) || recv_ty.mentions_error() {
            return false;
        }
        let (elem, mutable) = match strip_ptrs(&recv_ty) {
            Ty::Array { inner, .. } => (*inner, name.as_str() == "index_mut"),
            Ty::Slice { inner, mutable } => (*inner, mutable),
            _ => return false,
        };
        let mut args = std::mem::take(args);
        let index = args.pop().expect("two arguments");
        let seq = self.deref_all(args.pop().expect("two arguments"));
        let seq_ty = self.ty(seq.id);
        let recv = self.wrap(
            seq,
            Ty::Ptr {
                mutable: false,
                inner: Box::new(seq_ty),
            },
            |place| ExprKind::Ref {
                mutable: false,
                place,
            },
        );
        let usize_ty = self.decider.lookup.usize_ty().unwrap_or(Ty::Error);
        let got = self.ty(index.id);
        if !(got == usize_ty || got.mentions_error()) {
            if matches!(index.kind, ExprKind::Lit(Lit::Int(_))) {
                self.decider.meta.set_ty(index.id, usize_ty.clone());
            } else {
                let message = format!(
                    "an index into a `{}` is a `usize`, found `{}` in this copy",
                    strip_ptrs(&recv_ty).display(self.decider.defs),
                    got.display(self.decider.defs)
                );
                self.decider.copy_error(index.id, message);
                expr.kind = ExprKind::Error;
                return true;
            }
        }
        self.decider.meta.set_ty(
            expr.id,
            Ty::Ptr {
                mutable,
                inner: Box::new(elem),
            },
        );
        expr.kind = ExprKind::Intrinsic {
            name: Symbol::new("index"),
            args: vec![recv, index],
        };
        true
    }

    /// `recv.name(args)` on the concrete type `recv` has in this copy: the
    /// method found the way a call on that type finds it, the receiver
    /// borrowed or dereferenced to what its `self` takes, and each argument
    /// checked against its parameter. Arguments passed by name are bound to
    /// the parameters they name, a left-out defaulted one is filled with its
    /// default, and a method generic beyond its receiver is instantiated at
    /// the generic arguments the call wrote or its arguments' types.
    fn call(&mut self, expr: &mut Expr, call: &MemberCall) {
        let name = &call.name;
        let ExprKind::Call {
            callee,
            args,
            dispatch,
            ..
        } = &mut expr.kind
        else {
            return;
        };
        let Some(recv_ty) = args.first().map(|a| self.ty(a.id)) else {
            return;
        };
        if mentions_member(&recv_ty) {
            return;
        }
        if recv_ty.mentions_error() {
            expr.kind = ExprKind::Error;
            return;
        }
        // Indexing calls its `Index` (`IndexMut`) impl's method, never an
        // inherent method that happens to share its name.
        let only = match call.indexing {
            true => self.decider.lookup.lang_def(name.as_str()),
            false => None,
        };
        let found = match self
            .decider
            .lookup
            .method_of(self.decider.linked, &recv_ty, name, only)
        {
            Ok(found) => found,
            Err(why) => {
                self.decider.copy_error(expr.id, why);
                expr.kind = ExprKind::Error;
                return;
            }
        };
        let shown = format!("{}.{name}", strip_ptrs(&recv_ty).display(self.decider.defs));
        if !self.bind_args(expr.id, args, &call.names, &found, &shown) {
            expr.kind = ExprKind::Error;
            return;
        }
        let Some((sig, own_args)) = self.instantiate(expr.id, args, &call.targs, &found, &shown)
        else {
            expr.kind = ExprKind::Error;
            return;
        };
        let Ty::Func { params, .. } = &sig else {
            expr.kind = ExprKind::Error;
            return;
        };
        if params.len() != args.len() {
            let message = format!(
                "`{name}` takes {} argument(s) here, and this call passes {}",
                params.len().saturating_sub(1),
                args.len() - 1
            );
            self.decider.copy_error(expr.id, message);
            expr.kind = ExprKind::Error;
            return;
        }
        // The receiver, to what `self` takes: borrowed, or read through
        // pointers.
        let mut recv = args.remove(0);
        // A method a `distinct` type inherits takes the representation,
        // the same bits reinterpreted (as `sema::lower` does it).
        if let Some(repr) = found.repr.clone() {
            recv = self.deref_all(recv);
            recv = self.wrap(recv, repr, |value| ExprKind::Intrinsic {
                name: Symbol::new("cast"),
                args: vec![*value],
            });
            self.decider.meta.set(recv.id, ImplicitCast);
        }
        let want = params[0].clone();
        for _ in 0..8 {
            let got = self.ty(recv.id);
            if same_or_weaker(&got, &want) {
                break;
            }
            if let Ty::Ptr { mutable, inner } = &want
                && **inner == got
            {
                let mutable = *mutable;
                recv = self.wrap(recv, want.clone(), |place| ExprKind::Ref { mutable, place });
                break;
            }
            match got {
                Ty::Ptr { inner, .. } => {
                    recv = self.wrap(recv, *inner, |base| ExprKind::Deref { base });
                }
                _ => break,
            }
        }
        if !same_or_weaker(&self.ty(recv.id), &want) {
            let message = format!(
                "`{name}` takes its receiver as `{}`, and this one is a `{}`",
                want.display(self.decider.defs),
                recv_ty.display(self.decider.defs)
            );
            self.decider.copy_error(expr.id, message);
            expr.kind = ExprKind::Error;
            return;
        }
        args.insert(0, recv);
        // Each argument, as its parameter's type: a literal becomes one, an
        // integer widens to one, anything else has to be one.
        for (i, (arg, want)) in args.iter_mut().zip(params.iter()).enumerate().skip(1) {
            let got = self.ty(arg.id);
            // An untyped number inference typed as the parameter is a checked
            // conversion already (see `Mono::check_literal`), of that type.
            if same_or_weaker(&got, want) {
                continue;
            }
            // An untyped number passed by name, or to a parameter of a type
            // the method is generic over, had no parameter to take the type
            // of until now: it takes it here.
            let literal = match untyped_literal(self.decider.meta, arg).map(|l| &l.kind) {
                Some(ExprKind::Lit(Lit::Int(_))) => want.int_parts().is_some(),
                Some(ExprKind::Lit(Lit::Float(_))) => matches!(want, Ty::Float(_)),
                _ => false,
            };
            if literal {
                if !matches!(arg.kind, ExprKind::Lit(_))
                    && let ExprKind::Intrinsic { args: inner, .. } = &mut arg.kind
                    && let Some(lit) = inner.pop()
                {
                    *arg = lit;
                }
                self.decider.meta.set_ty(arg.id, want.clone());
                continue;
            }
            if got.mentions_error() {
                continue;
            }
            let widens = matches!((got.int_parts(), want.int_parts()),
                (Some(f), Some(t)) if crate::sema::ty::int_widens(f, t));
            if widens {
                let placeholder = Expr {
                    id: arg.id,
                    kind: ExprKind::Error,
                };
                let value = std::mem::replace(arg, placeholder);
                let id = self.decider.fresh(value.id, Some(want.clone()));
                self.decider.meta.set(id, ImplicitCast);
                *arg = Expr {
                    id,
                    kind: ExprKind::Intrinsic {
                        name: Symbol::new("cast"),
                        args: vec![value],
                    },
                };
                continue;
            }
            let message = format!(
                "argument {i} of `{name}` is a `{}`, found `{}` in this copy",
                want.display(self.decider.defs),
                got.display(self.decider.defs)
            );
            self.decider.copy_error(arg.id, message);
        }
        if let Some(tag) = found.intrinsic {
            let mut args = std::mem::take(args);
            expr.kind = if tag.as_str() == "len" {
                // What lowering makes of `.len()`: the length of the sequence
                // behind the receiver, a constant for an array.
                let base = self.deref_all(args.remove(0));
                match self.ty(base.id) {
                    Ty::Array { len, .. } if let Some(n) = len.value() => {
                        ExprKind::Lit(Lit::Int(n.into()))
                    }
                    _ => ExprKind::Intrinsic {
                        name: tag,
                        args: vec![base],
                    },
                }
            } else {
                ExprKind::Intrinsic { name: tag, args }
            };
            return;
        }
        self.decider.meta.set_ty(callee.id, sig.clone());
        let own_args: Vec<GenericArg> = own_args.into_iter().map(GenericArg::Ty).collect();
        match found.trait_def {
            // A call through a trait object: its vtable's slot.
            Some(trait_def)
                if matches!(strip_ptrs(&recv_ty), Ty::Dyn { def, .. }
                    if self.decider.defs.resolve_alias(def) == trait_def) =>
            {
                callee.kind = ExprKind::Global(found.target);
                *dispatch = Dispatch::Virtual {
                    trait_def,
                    method: found.target,
                };
            }
            Some(trait_def) => {
                callee.kind = ExprKind::Global(found.target);
                *dispatch = Dispatch::Generic {
                    trait_def,
                    method: found.target,
                    self_ty: found.repr.clone().unwrap_or_else(|| strip_ptrs(&recv_ty)),
                    trait_args: Vec::new(),
                };
                // The method's own arguments, which selecting the impl's
                // method takes from the call (see `Mono::select`).
                if !own_args.is_empty() {
                    self.decider.meta.set(expr.id, Instantiation(own_args));
                }
            }
            None => {
                callee.kind = ExprKind::Global(found.target);
                *dispatch = Dispatch::Static;
                // Its own arguments first, then its impl's (see [`Generics`]).
                let mut targs = own_args;
                targs.extend(found.args);
                if !targs.is_empty() {
                    self.decider.meta.set(expr.id, Instantiation(targs));
                }
            }
        }
    }

    /// Put the arguments after the receiver in `args` in the order of the
    /// found method's parameters: positional ones first, each one passed by
    /// name (`names`) where its parameter is, and each defaulted parameter
    /// left out filled with its default. Whether that worked; what did not is
    /// reported.
    fn bind_args(
        &mut self,
        at: IrId,
        args: &mut Vec<Expr>,
        names: &[Option<Symbol>],
        found: &FoundMethod,
        shown: &str,
    ) -> bool {
        let Ty::Func { params, .. } = &found.sig else {
            return false;
        };
        let wanted = params.len().saturating_sub(1);
        let written = args.len().saturating_sub(1);
        if names.iter().all(Option::is_none) && written >= wanted {
            return true;
        }
        let Some(declared) = self
            .decider
            .lookup
            .value_params(found.params_of)
            .filter(|p| p.len() == wanted)
        else {
            let message = format!(
                "`{shown}` takes {wanted} argument(s) here, and this call passes {written}"
            );
            self.decider.copy_error(at, message);
            return false;
        };
        let given: Vec<Expr> = args.drain(1..).collect();
        let mut slots: Vec<Option<Expr>> = (0..wanted).map(|_| None).collect();
        let mut ok = true;
        let mut next = 0;
        let names = names.iter().chain(std::iter::repeat(&None));
        for (arg, arg_name) in given.into_iter().zip(names) {
            let slot = match arg_name {
                None => {
                    next += 1;
                    if next > wanted {
                        let message = format!(
                            "`{shown}` takes {wanted} argument(s) here, and this call passes \
                             {written}"
                        );
                        self.decider.copy_error(at, message);
                        return false;
                    }
                    next - 1
                }
                Some(n) => match declared.iter().position(|p| &p.name == n) {
                    Some(i) => i,
                    None => {
                        let message = format!("`{shown}` has no parameter `{n}` in this copy");
                        self.decider.copy_error(arg.id, message);
                        ok = false;
                        continue;
                    }
                },
            };
            if slots[slot].is_some() {
                let message = format!(
                    "argument `{}` of `{shown}` is passed twice in this copy",
                    declared[slot].name
                );
                self.decider.copy_error(arg.id, message);
                ok = false;
                continue;
            }
            slots[slot] = Some(arg);
        }
        for (slot, param) in slots.iter_mut().zip(&declared) {
            if slot.is_some() {
                continue;
            }
            let default = match param.lowered {
                Some(crate::sema::decl::ParamDefault::Value(id)) => self
                    .decider
                    .meta
                    .get::<super::DefaultValue>(id)
                    .map(|super::DefaultValue(e)| e),
                _ => None,
            };
            match default {
                Some(e) => *slot = Some(e),
                None => {
                    let message = match param.lowered {
                        Some(crate::sema::decl::ParamDefault::CallerLocation) => format!(
                            "`{shown}` defaults `{}` to `#caller_location`, which a call \
                             found per copy cannot fill in yet: pass it",
                            param.name
                        ),
                        _ => format!(
                            "`{shown}` takes `{}`, which this call leaves out in this copy",
                            param.name
                        ),
                    };
                    self.decider.copy_error(at, message);
                    ok = false;
                }
            }
        }
        args.extend(slots.into_iter().flatten());
        ok
    }

    /// The found method's signature at its own generic arguments, and those
    /// arguments: the ones the call wrote (`targs`), or, when it wrote none,
    /// the types its arguments give them. `None` when they cannot be told;
    /// that is reported.
    fn instantiate(
        &mut self,
        at: IrId,
        args: &[Expr],
        targs: &[Ty],
        found: &FoundMethod,
        shown: &str,
    ) -> Option<(Ty, Vec<Ty>)> {
        if found.own.is_empty() && targs.is_empty() {
            return Some((found.sig.clone(), Vec::new()));
        }
        let defs = self.decider.defs;
        let method = defs.get(found.target).name.clone();
        if found.own.len() != targs.len() && !targs.is_empty() {
            let message = format!(
                "`{shown}` takes {} generic argument(s) in this copy, and this call passes {}",
                found.own.len(),
                targs.len()
            );
            self.decider.copy_error(at, message);
            return None;
        }
        if let Some(&p) = found
            .own
            .iter()
            .find(|&&p| defs.get(p).kind == DefKind::ConstParam)
        {
            let message = format!(
                "`{shown}` takes the `const` generic argument `{}`, which a call found per copy \
                 cannot pass yet",
                defs.get(p).name
            );
            self.decider.copy_error(at, message);
            return None;
        }
        let Ty::Func { params, ret, .. } = &found.sig else {
            return None;
        };
        if !targs.is_empty() {
            let own_args = targs.to_vec();
            return Some((subst_own(&found.own, &own_args, &found.sig), own_args));
        }
        if mentions_any(ret, &found.own) {
            let message = format!(
                "what `{shown}` returns depends on its generic arguments, so this call has to \
                 write them (`.{method}.<...>()`)"
            );
            self.decider.copy_error(at, message);
            return None;
        }
        // Each argument's type, matched against its parameter's.
        let mut bindings = Subst::default();
        for (arg, want) in args.iter().zip(params).skip(1) {
            let mut got = self.ty(arg.id);
            // An untyped number passed where a parameter of the method's own
            // is wanted is the type such a literal defaults to.
            let own_param = matches!(want, Ty::Nominal { def, args }
                if args.is_empty() && found.own.contains(def));
            if got.mentions_error() && own_param {
                let default = match untyped_literal(self.decider.meta, arg).map(|l| &l.kind) {
                    Some(ExprKind::Lit(Lit::Int(_))) => self.decider.lookup.lang_ty("isize"),
                    Some(ExprKind::Lit(Lit::Float(_))) => Some(Ty::Float(FloatWidth::F64)),
                    _ => None,
                };
                if let Some(t) = default {
                    got = t;
                }
            }
            if got.mentions_error() {
                continue;
            }
            let _ = match_ty(&found.own, want, &got, &mut bindings);
        }
        let mut own_args = Vec::with_capacity(found.own.len());
        for p in &found.own {
            match bindings.tys.get(p) {
                Some(t) => own_args.push(t.clone()),
                None => {
                    let message = format!(
                        "the generic argument `{}` of `{shown}` cannot be told from this \
                         call's arguments in this copy: write it (`.{method}.<...>()`)",
                        defs.get(*p).name
                    );
                    self.decider.copy_error(at, message);
                    return None;
                }
            }
        }
        Some((subst_own(&found.own, &own_args, &found.sig), own_args))
    }
}

/// The number literal `arg` is, as written: itself, or the literal inside the
/// conversion inference put on one it defaulted.
fn untyped_literal<'e>(meta: &Meta, arg: &'e Expr) -> Option<&'e Expr> {
    match &arg.kind {
        ExprKind::Lit(Lit::Int(_) | Lit::Float(_)) => Some(arg),
        ExprKind::Intrinsic { name, args }
            if name.as_str() == "cast" && meta.has::<ImplicitCast>(arg.id) =>
        {
            match args.as_slice() {
                [
                    lit @ Expr {
                        kind: ExprKind::Lit(Lit::Int(_) | Lit::Float(_)),
                        ..
                    },
                ] => Some(lit),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether a value of type `got` is one of type `want` as it is: the same
/// type, or a `*mut T` where a `*T` is wanted.
fn same_or_weaker(got: &Ty, want: &Ty) -> bool {
    match (got, want) {
        (
            Ty::Ptr {
                mutable: true,
                inner: a,
            },
            Ty::Ptr {
                mutable: false,
                inner: b,
            },
        ) => a == b,
        _ => got == want,
    }
}

impl VisitorMut for Decider<'_, '_> {
    fn visit_expr(&mut self, expr: &mut Expr) {
        if let Some(ComptimeLoop { param }) = self.meta.get::<ComptimeLoop>(expr.id) {
            self.unroll(expr, param);
        } else if self.meta.has::<ComptimeBranch>(expr.id) {
            self.decide(expr);
        }
        // What was chosen may hold forms of its own.
        walk_expr_mut(self, expr);
    }
}

/// Names the member each `v.[m]` of one loop reads in one copy of its body
/// (see [`Decider::pick`]).
struct Picker<'d, 'a, 'b> {
    decider: &'d mut Decider<'a, 'b>,
    param: DefId,
    name: &'d str,
}

impl VisitorMut for Picker<'_, '_, '_> {
    fn visit_expr(&mut self, expr: &mut Expr) {
        walk_expr_mut(self, expr);
        let picked = self
            .decider
            .meta
            .get::<MemberPick>(expr.id)
            .is_some_and(|p| p.param == self.param);
        if !picked {
            return;
        }
        let ExprKind::Field { base, .. } = &mut expr.kind else {
            return;
        };
        let bty = self.decider.meta.ty_or_error(base.id);
        let Some((name, def, _)) = self.decider.member_of(&bty, self.name) else {
            if !bty.mentions_error() {
                let shown = bty.display(self.decider.defs);
                self.decider.error(
                    expr.id,
                    format!(
                        "`v.[m]` reads the member `{}`, which `{shown}` does not have: `v` is \
                         a struct or a tuple with the members the loop iterates",
                        self.name
                    ),
                );
            }
            expr.kind = ExprKind::Error;
            return;
        };
        let placeholder = Box::new(Expr {
            id: expr.id,
            kind: ExprKind::Error,
        });
        let base = std::mem::replace(base, placeholder);
        expr.kind = match (&bty, name.as_str().parse::<u64>()) {
            (Ty::Tuple(_), Ok(index)) => ExprKind::TupleIndex { base, index },
            _ => ExprKind::Field { base, name, def },
        };
    }
}

/// Collects the concrete types whose member a `v.[m]` of the loop over
/// `param` reads, each with the steps the body took from the member (see
/// [`Ty::Deferred`]).
struct MemberBases<'a, 'o> {
    meta: &'a Meta,
    param: Option<DefId>,
    out: &'o mut Vec<(Ty, Vec<MemberStep>)>,
}

impl MemberBases<'_, '_> {
    fn ty(&mut self, ty: &Ty) {
        match ty {
            Ty::Deferred { base, member, path } => {
                if *member == self.param {
                    // The member itself is resolved first: every step starts
                    // from it.
                    for n in 0..=path.len() {
                        let key = ((**base).clone(), path[..n].to_vec());
                        if !self.out.contains(&key) {
                            self.out.push(key);
                        }
                    }
                }
                self.ty(base);
            }
            Ty::Nominal { args, .. } | Ty::Tuple(args) => args.iter().for_each(|a| self.ty(a)),
            Ty::Ptr { inner, .. }
            | Ty::Slice { inner, .. }
            | Ty::Array { inner, .. }
            | Ty::Spread(inner) => self.ty(inner),
            Ty::Struct(fields) => fields.iter().for_each(|(_, t)| self.ty(t)),
            Ty::Func { params, ret, .. } => {
                params.iter().for_each(|p| self.ty(p));
                self.ty(ret);
            }
            _ => {}
        }
    }

    fn id(&mut self, id: IrId) {
        if let Some(t) = self.meta.ty(id) {
            self.ty(&t);
        }
        if let Some(Instantiation(args)) = self.meta.get::<Instantiation>(id) {
            for a in &args {
                if let GenericArg::Ty(t) = a {
                    self.ty(t);
                }
            }
        }
    }
}

impl MemberBases<'_, '_> {
    fn visit_block_ref(&mut self, block: &Block) {
        super::Visitor::visit_block(self, block);
    }
}

impl super::Visitor for MemberBases<'_, '_> {
    fn visit_block(&mut self, block: &Block) {
        self.id(block.id);
        super::walk_block(self, block);
    }

    fn visit_pattern(&mut self, pattern: &Pattern) {
        self.id(pattern.id);
        super::walk_pattern(self, pattern);
    }

    fn visit_expr(&mut self, expr: &Expr) {
        self.id(expr.id);
        if let ExprKind::Call {
            dispatch:
                Dispatch::Generic {
                    self_ty,
                    trait_args,
                    ..
                },
            ..
        } = &expr.kind
        {
            self.ty(self_ty);
            trait_args.iter().for_each(|t| self.ty(t));
        }
        super::walk_expr(self, expr);
    }
}

/// The name a member's description (`core.reflect.Member`) holds: its first
/// field.
fn member_name(v: &ConstValue) -> Option<String> {
    match v {
        ConstValue::Frozen { value, .. } => member_name(value),
        ConstValue::Aggregate(items) => match items.first() {
            Some(ConstValue::Str(s)) => Some(s.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// The most copies one `comptime for` makes of its body.
const UNROLL_LIMIT: usize = 65_536;

/// The values a `comptime for` over `v` iterates: a range's, or an array's
/// elements. Each is a scalar, which is all a loop variable typed once can be.
fn sequence(v: ConstValue) -> Result<Vec<ConstValue>, String> {
    let items = match v {
        ConstValue::Variant { name, payload } => {
            let bounds = match payload.as_slice() {
                [ConstValue::Int(lo), ConstValue::Int(hi)] => Some((lo.clone(), hi.clone())),
                _ => None,
            };
            let (lo, hi) = match (bounds, name.as_str()) {
                (Some((lo, hi)), "inclusive") => (lo, hi + 1),
                (Some((lo, hi)), "exclusive") => (lo, hi),
                _ => return Err("a `comptime for` range needs both bounds".into()),
            };
            // A range that runs backwards is empty, as a `for` over it would be.
            let count = if hi > lo { hi.clone() - &lo } else { 0.into() };
            if count > UNROLL_LIMIT.into() {
                return Err(format!(
                    "this `comptime for` would make {count} copies of its body, more than the \
                     {UNROLL_LIMIT} allowed"
                ));
            }
            let mut out = Vec::new();
            let mut n = lo;
            while n < hi {
                out.push(ConstValue::Int(n.clone()));
                n += 1;
            }
            return Ok(out);
        }
        ConstValue::Aggregate(items) => items,
        ConstValue::Frozen { value, .. } => return sequence(*value),
        other => {
            return Err(format!(
                "a `comptime for` iterates a range or an array, found `{}`",
                other.display()
            ));
        }
    };
    if items.len() > UNROLL_LIMIT {
        return Err(format!(
            "this `comptime for` would make {} copies of its body, more than the \
             {UNROLL_LIMIT} allowed",
            items.len()
        ));
    }
    // A scalar is written into each copy as its literal, anything else (a
    // member's description) carried as its value.
    Ok(items)
}

// ===< Cloning one body into one instantiation >===

/// Renumbers a cloned body and substitutes its types (see
/// [`Mono::instantiate`]).
struct Cloner<'a> {
    meta: &'a Meta,
    subst: &'a Subst,
    /// A trait's associated **constant** → the one the selected impl supplies.
    ///
    /// A default body is written in the trait's terms: `Self.BITS` reads the
    /// trait's own declaration, which holds no value. This is where it becomes
    /// the impl's — the one point at which the body and a concrete `Self` are
    /// both in hand. Associated *types* need no map: they are types, and the
    /// ordinary type substitution carries them. Empty for every instantiation
    /// that is not a default body.
    assoc: HashMap<DefId, DefId>,
    /// The fresh ids of the calls through a trait whose receiver was the type
    /// of a `v.[m]` (see [`Mono::per_copy`]).
    picked: Vec<IrId>,
}

impl Cloner<'_> {
    /// A fresh id carrying `old`'s facts, with every type substituted.
    fn renumber(&self, old: IrId) -> IrId {
        let new = self.meta.fresh();
        if let Some(span) = self.meta.span(old) {
            self.meta.set_span(new, span);
        }
        if let Some(ty) = self.meta.ty(old) {
            self.meta.set_ty(new, subst_ty(self.subst, &ty));
        }
        let directives = self.meta.directives(old);
        if !directives.is_empty() {
            self.meta.set_directives(new, directives);
        }
        if self.meta.has::<ImplicitCast>(old) {
            self.meta.set(new, ImplicitCast);
        }
        if self.meta.has::<RangeReported>(old) {
            self.meta.set(new, RangeReported);
        }
        if self.meta.has::<crate::ir::SpreadArgs>(old) {
            self.meta.set(new, crate::ir::SpreadArgs);
        }
        if self.meta.has::<ComptimeBranch>(old) {
            self.meta.set(new, ComptimeBranch);
        }
        if let Some(l) = self.meta.get::<ComptimeLoop>(old) {
            self.meta.set(new, l);
        }
        if let Some(p) = self.meta.get::<MemberPick>(old) {
            self.meta.set(new, p);
        }
        if self.meta.has::<MemberField>(old) {
            self.meta.set(new, MemberField);
        }
        if let Some(mut c) = self.meta.get::<MemberCall>(old) {
            c.targs = c.targs.iter().map(|t| subst_ty(self.subst, t)).collect();
            self.meta.set(new, c);
        }
        // The value of an outer loop's variable a copy carries on its read
        // (see `ExprKind::ConstParam` below), kept by an inner loop's copies.
        if let Some(v) = self.meta.get::<ConstValue>(old) {
            self.meta.set(new, v);
        }
        if let Some(c) = self.meta.get::<super::DeferredCoerce>(old) {
            self.meta.set(
                new,
                super::DeferredCoerce {
                    from: subst_ty(self.subst, &c.from),
                    to: subst_ty(self.subst, &c.to),
                },
            );
        }
        if let Some(DeferredBounds(bounds)) = self.meta.get::<DeferredBounds>(old) {
            let bounds = bounds
                .into_iter()
                .map(|b| super::DeferredBound {
                    self_ty: subst_ty(self.subst, &b.self_ty),
                    trait_def: subst_trait(self.subst, b.trait_def),
                    args: b.args.iter().map(|a| subst_ty(self.subst, a)).collect(),
                })
                .collect();
            self.meta.set(new, DeferredBounds(bounds));
        }
        // Which locals live in cells is a fact about the body, and every
        // instantiation of it has the same ones.
        if let Some(b) = self.meta.get::<crate::ir::Boxed>(old) {
            self.meta.set(new, b);
        }
        // A nested call's own generic arguments travel with it, substituted: a
        // `push` inside `Vec.<T>.extend` is instantiated at `T`, and this is
        // where `T` becomes the argument the enclosing instantiation chose.
        if let Some(Instantiation(args)) = self.meta.get::<Instantiation>(old) {
            let args = args
                .iter()
                .map(|a| match a {
                    GenericArg::Ty(t) => GenericArg::Ty(subst_ty(self.subst, t)),
                    GenericArg::Const(k) => GenericArg::Const(subst_const(self.subst, k)),
                    GenericArg::Trait(t) => GenericArg::Trait(subst_trait(self.subst, *t)),
                })
                .collect();
            self.meta.set(new, Instantiation(args));
        }
        new
    }

    fn binding(&self, b: &mut Binding) {
        b.id = self.renumber(b.id);
    }
}

impl VisitorMut for Cloner<'_> {
    fn visit_function(&mut self, func: &mut Function) {
        func.id = self.renumber(func.id);
        for p in &mut func.params {
            p.id = self.renumber(p.id);
        }
        walk_function_mut(self, func);
    }

    fn visit_block(&mut self, block: &mut Block) {
        block.id = self.renumber(block.id);
        walk_block_mut(self, block);
    }

    fn visit_stmt(&mut self, stmt: &mut super::Stmt) {
        stmt.id = self.renumber(stmt.id);
        walk_stmt_mut(self, stmt);
    }

    fn visit_arm(&mut self, arm: &mut Arm) {
        arm.id = self.renumber(arm.id);
        crate::ir::walk_arm_mut(self, arm);
    }

    fn visit_pattern(&mut self, pattern: &mut Pattern) {
        pattern.id = self.renumber(pattern.id);
        // The two forms that carry a `Binding` of their own: the walk below
        // reaches sub-*patterns*, and a binding is not one.
        match &mut pattern.kind {
            PatternKind::At { binding, .. } => self.binding(binding),
            PatternKind::Slice {
                rest: Some(Some(b)),
                ..
            } => self.binding(b),
            _ => {}
        }
        walk_pattern_mut(self, pattern);
    }

    fn visit_expr(&mut self, expr: &mut Expr) {
        expr.id = self.renumber(expr.id);
        match &mut expr.kind {
            // A `const` generic parameter has no storage: it *is* the value the
            // instantiation chose, and this is the point at which it becomes
            // one. Leaving it as a name would leave the IR referring to a
            // parameter that no longer exists.
            ExprKind::ConstParam(def) => match self.subst.consts.get(def) {
                Some(k) => match const_lit(k) {
                    Some(lit) => expr.kind = ExprKind::Lit(lit),
                    // A value no literal writes — a member's description in a
                    // `comptime for` over members — stays the parameter's
                    // read, carrying the value: the const evaluator folds it
                    // and lowering emits it as constant data.
                    None => {
                        if let Const::Value(a) = k {
                            self.meta.set(expr.id, a.value.clone());
                        }
                    }
                },
                None => {}
            },
            // An associated constant a default body read off the trait, now
            // read off the impl that was selected. Without this the body keeps
            // pointing at the trait's bodyless declaration, which holds no
            // value at all, and what reaches the machine is whatever happens to
            // be at that symbol.
            ExprKind::Global(def) => {
                if let Some(&target) = self.assoc.get(def) {
                    *def = target;
                }
            }
            // The two expression forms that carry a type of their own. Both are
            // written in the declaration's terms and both have to arrive in the
            // instantiation's.
            ExprKind::DynCast { concrete, .. } => {
                *concrete = subst_ty(self.subst, concrete);
            }
            ExprKind::Call {
                dispatch:
                    Dispatch::Generic {
                        self_ty,
                        trait_args,
                        ..
                    },
                ..
            } => {
                let substituted = subst_ty(self.subst, self_ty);
                if mentions_member(self_ty) && !mentions_member(&substituted) {
                    self.picked.push(expr.id);
                }
                *self_ty = substituted;
                for a in trait_args.iter_mut() {
                    *a = subst_ty(self.subst, a);
                }
            }
            // A `cast` of a `v.[m]`, which each copy checks is a conversion
            // its member has (see `Mono::check_literal`).
            ExprKind::Intrinsic { name, args }
                if name.as_str() == "cast"
                    && args
                        .first()
                        .and_then(|a| self.meta.ty(a.id))
                        .is_some_and(|t| {
                            mentions_member(&t) && !mentions_member(&subst_ty(self.subst, &t))
                        }) =>
            {
                self.picked.push(expr.id);
            }
            ExprKind::Call {
                dispatch: Dispatch::Func { self_ty },
                ..
            } => {
                *self_ty = subst_ty(self.subst, self_ty);
            }
            _ => {}
        }
        walk_expr_mut(self, expr);
    }
}

/// Whether `ty` is, or holds, the type of a `v.[m]` (see [`Ty::Deferred`]).
fn mentions_member(ty: &Ty) -> bool {
    match ty {
        Ty::Deferred { .. } => true,
        Ty::Nominal { args, .. } | Ty::Tuple(args) => args.iter().any(mentions_member),
        Ty::Ptr { inner, .. } | Ty::Slice { inner, .. } | Ty::Array { inner, .. } => {
            mentions_member(inner)
        }
        _ => false,
    }
}

/// The literal a `const` argument becomes where its parameter was used as a
/// value.
fn const_lit(k: &Const) -> Option<Lit> {
    match k {
        Const::Width(n) => Some(Lit::Int((*n).into())),
        Const::Value(a) => match &a.value {
            ConstValue::Int(n) => Some(Lit::Int(n.clone())),
            ConstValue::Float(f) => Some(Lit::Float(*f)),
            ConstValue::Bool(b) => Some(Lit::Bool(*b)),
            ConstValue::Char(c) => Some(Lit::Char(*c)),
            ConstValue::Str(s) => Some(Lit::Str(s.clone())),
            ConstValue::Bytes(b) => Some(Lit::Bytes(b.clone())),
            _ => None,
        },
        _ => None,
    }
}

// ===< Mangling (`design/lir.md` §7) >===

/// The symbol `origin` instantiated at `args` will have in the object file.
///
/// The scheme is Itanium-flavoured because the length-prefixed form is easy to
/// demangle and uses only characters every object format accepts. Its one
/// requirement is **injectivity**: two instantiations a linker could confuse must
/// encode differently, and the same instantiation reached twice must encode the
/// same way. Everything else is secondary to that.
///
/// `@link_name("...")` wins outright when it is present — the program named the
/// symbol, and a mangled version of a name someone chose for a C library to find
/// is of no use to anyone. `@no_mangle` is the same statement with the name left
/// out: emit it under the one the program wrote. An `extern` function with no
/// `@link_name` mangles to its bare name, because that is what C expects.
///
/// Both give up injectivity, and deliberately: a name a linker outside this
/// program has to write is a name this compiler does not get to choose. Two
/// declarations claiming one symbol is a collision the linker reports, which is
/// the same place C reports it.
///
/// The arguments are split where [`Generics::own`] says: the enclosing impl's go
/// on the type the impl is for, the function's own on the function, so
/// `core.Vec.<i32>.push` mangles the way `design/lir.md` §7 writes it.
///
/// `impl_self` is the self type of the anonymous impl namespace `origin` is
/// declared in, when it is declared in one: that component is written `M` + the
/// type rather than as its `<impl []T>` label.
fn mangle(
    defs: &DefTable,
    externs: &HashMap<DefId, Symbol>,
    origin: DefId,
    args: &[GenericArg],
    own: usize,
    qual: Option<&Ty>,
    impl_self: Option<&Ty>,
) -> Symbol {
    let d = defs.get(origin);
    if let Some(link) = d.directives.iter().find(|x| x.is("link_name"))
        && let Some(crate::sema::def::DirectiveArg::Str(name)) = link.args.first()
    {
        return name.clone();
    }
    if d.directives.iter().any(|x| x.is("no_mangle")) {
        return d.name.clone();
    }
    let path = if d.canonical.is_empty() {
        vec![d.name.clone()]
    } else {
        d.canonical.clone()
    };
    if args.is_empty()
        && let Some(symbol) = externs.get(&origin)
    {
        return symbol.clone();
    }

    let own = own.min(args.len());
    let (own_args, inherited) = args.split_at(own);
    let mut s = String::from("_NC");
    // Every component but the last is the path to the member; the last is the
    // member itself, and the trait qualifier goes between them.
    let (head, member) = path.split_at(path.len() - 1);
    for (i, seg) in head.iter().enumerate() {
        // `M` + the self type for a structural impl's namespace. It stands where
        // a component stands, and a component starts with a digit, so the letter
        // is enough to tell them apart; a type's encoding is prefix-free, so
        // nothing is needed to end it.
        match impl_self {
            Some(t) if i + 1 == head.len() => {
                s.push('M');
                push_ty(&mut s, defs, t);
            }
            _ => push_len(&mut s, seg.as_str()),
        }
        // The impl's arguments belong to the type the impl is for, which is the
        // component before the member.
        if i + 1 == head.len() && !inherited.is_empty() {
            push_args(&mut s, defs, inherited);
        }
    }
    // `X` + the trait: what this member implements, for the impls that a path
    // alone cannot tell apart (see [`Mono::trait_qualifier`]). It is a letter, so
    // the length-prefixed path before it ends unambiguously.
    if let Some(t) = qual.filter(|_| !head.is_empty()) {
        s.push('X');
        push_ty(&mut s, defs, t);
    }
    push_len(&mut s, member[0].as_str());
    // Nowhere to hang the impl's arguments (a one-component path — a free
    // function reached through a blanket impl): they still have to be in the
    // symbol, so they join the function's own.
    let mut trailing = own_args.to_vec();
    if head.is_empty() {
        trailing.splice(0..0, inherited.iter().cloned());
    }
    if !trailing.is_empty() {
        push_args(&mut s, defs, &trailing);
    }
    Symbol::new(&s)
}

/// The symbol a **global** is emitted under.
///
/// A `#static` is not instantiated, so it has no [`Instance`] to carry a name —
/// but it still needs one the linker can see, so it mangles the way a function
/// does: the same length-prefixed path, under its own tag. `@link_name` and
/// `@no_mangle` win outright, for the reason they win on a function.
///
/// It is **not** injective on its own, and cannot be: a `#static` written inside
/// a function body has no canonical path — its name is whatever the source wrote
/// in that body, and two functions may each write `n`. Uniqueness is therefore
/// the caller's, and `lir::lower` is where it happens, because that is the one
/// place every global in the program passes through.
/// The symbol a function with no body links to: an `extern("c")` one's own name,
/// and a `#lang` hook's slot, which the program's build defines
/// ([`crate::lir::lower`]).
fn fixed_symbol(defs: &DefTable, f: &super::Function) -> Symbol {
    let d = defs.get(f.def);
    match (&f.extern_abi, &d.lang) {
        (None, Some(tag)) => hook_symbol(tag),
        _ => d.name.clone(),
    }
}

/// The slot a call to the `#lang` hook `tag` links to.
pub fn hook_symbol(tag: &Symbol) -> Symbol {
    Symbol::new(&format!("_NElang_{tag}"))
}

pub fn global_symbol(defs: &DefTable, def: DefId) -> Symbol {
    let d = defs.get(def);
    if let Some(link) = d.directives.iter().find(|x| x.is("link_name"))
        && let Some(crate::sema::def::DirectiveArg::Str(name)) = link.args.first()
    {
        return name.clone();
    }
    if d.directives.iter().any(|x| x.is("no_mangle")) {
        return d.name.clone();
    }
    let path = if d.canonical.is_empty() {
        vec![d.name.clone()]
    } else {
        d.canonical.clone()
    };
    let mut s = String::from("_NG");
    for seg in &path {
        push_len(&mut s, seg.as_str());
    }
    Symbol::new(&s)
}

/// The mangled encoding of one type, on its own.
///
/// Exposed because it is the right **cache key** for anything keyed by a type:
/// its one job is injectivity, so two types share it precisely when they are the
/// same type. [`Ty`] itself cannot be one — a `const` argument may hold a float,
/// so there is no `Hash` and no `Eq` — and a display string is not injective
/// either, because two types in different namespaces can print alike.
pub fn type_key(defs: &DefTable, ty: &Ty) -> String {
    let mut s = String::new();
    push_ty(&mut s, defs, ty);
    s
}

/// One length-prefixed path component.
///
/// A component that is not an identifier — an `<impl []T>` label reached some
/// way [`mangle`] could not replace with its type — is written `L` + the
/// length-prefixed text with every byte outside `[A-Za-z0-9]` escaped as `_` and
/// two hex digits. The escape is injective and uses only characters every
/// object format accepts, and the `L` keeps `a_5f` written as an identifier
/// apart from `a_` escaped.
fn push_len(s: &mut String, text: &str) {
    let plain = text
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80);
    if plain {
        s.push_str(&text.len().to_string());
        s.push_str(text);
        return;
    }
    let mut escaped = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() {
            escaped.push(b as char);
        } else {
            escaped.push_str(&format!("_{b:02x}"));
        }
    }
    s.push('L');
    s.push_str(&escaped.len().to_string());
    s.push_str(&escaped);
}

fn push_args(s: &mut String, defs: &DefTable, args: &[GenericArg]) {
    s.push('I');
    for a in args {
        match a {
            GenericArg::Ty(t) => push_ty(s, defs, t),
            GenericArg::Const(k) => push_const(s, defs, k),
            // A trait argument: its path, as a trait object's is.
            GenericArg::Trait(t) => {
                s.push('T');
                for seg in &defs.get(*t).canonical {
                    push_len(s, seg.as_str());
                }
                if defs.get(*t).canonical.is_empty() {
                    push_len(s, defs.get(*t).name.as_str());
                }
                s.push('E');
            }
        }
    }
    s.push('E');
}

/// Encode one type argument.
///
/// A primitive mangles **as a primitive** even though it is sugar: `i32` is
/// `int.<32>` in the type system, and encoding it that way would make every
/// symbol in every program longer to record something no two types disagree
/// about. The sugar is the canonical spelling here.
fn push_ty(s: &mut String, defs: &DefTable, ty: &Ty) {
    match ty {
        Ty::Int { signed, width } => match width.bits() {
            Some(n) => {
                s.push(if *signed { 'i' } else { 'u' });
                s.push_str(&n.to_string());
            }
            // A width still symbolic at this point is a `const` parameter of an
            // impl's self type (see [`mangle`]) or a defect. Either way it keeps
            // its signedness, so `impl <const N> T for int.<N>` and its `uint`
            // twin stay apart.
            None => {
                s.push(if *signed { 'i' } else { 'u' });
                push_const(s, defs, width);
            }
        },
        Ty::Float(w) => {
            s.push('f');
            s.push_str(match w {
                FloatWidth::F16 => "16",
                FloatWidth::F32 => "32",
                FloatWidth::F64 => "64",
                FloatWidth::F128 => "128",
            });
        }
        Ty::Bool => s.push('b'),
        Ty::Char => s.push('c'),
        Ty::Void => s.push('v'),
        Ty::Never => s.push('N'),
        // `opaque` mangles even though no value of it exists: it is the pointee
        // of a `*opaque`, and `*opaque` and `*u8` are different types that must
        // not share a symbol.
        Ty::Opaque => s.push('O'),
        // Substituted by the copy that names a member; never in a symbol.
        Ty::Deferred { base, .. } => {
            s.push('M');
            push_ty(s, defs, base);
        }
        Ty::Ptr { mutable, inner } => {
            s.push('P');
            if *mutable {
                s.push('m');
            }
            push_ty(s, defs, inner);
        }
        Ty::Slice { mutable, inner } => {
            s.push('S');
            if *mutable {
                s.push('m');
            }
            push_ty(s, defs, inner);
        }
        Ty::Array { len, inner, .. } => {
            s.push('A');
            s.push_str(&len.value().map(|n| n.to_string()).unwrap_or_default());
            push_ty(s, defs, inner);
        }
        Ty::Tuple(elems) => {
            s.push('T');
            for e in elems {
                push_ty(s, defs, e);
            }
            s.push('E');
        }
        // An anonymous struct: `X`, then each field as its length-prefixed name
        // followed by its type, then `E`. The names are part of the encoding
        // because they are part of the type — `struct { a: i32 }` and
        // `struct { b: i32 }` are two types and must not mangle alike — and the
        // fields arrive sorted, so one type has one encoding.
        Ty::Struct(fields) => {
            s.push('X');
            for (name, t) in fields {
                push_len(s, name.as_str());
                push_ty(s, defs, t);
            }
            s.push('E');
        }
        Ty::Func { params, ret, .. } => {
            s.push('F');
            for p in params {
                push_ty(s, defs, p);
            }
            s.push('E');
            push_ty(s, defs, ret);
        }
        Ty::Dyn { def: d, assoc } => {
            s.push('D');
            for seg in &defs.get(*d).canonical {
                push_len(s, seg.as_str());
            }
            // The pins are part of the type: `dyn Func(i32) -> i32` and `dyn
            // Func(str)` are two object types with two vtable layouts, and a
            // key that left them out gave both one.
            let mut pins: Vec<_> = assoc.iter().collect();
            pins.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
            for (name, ty) in pins {
                s.push('A');
                push_len(s, name.as_str());
                push_ty(s, defs, ty);
            }
            s.push('E');
        }
        // The pointer-sized integers have an encoding of their own, `is` / `us`,
        // rather than the path of the `core` declaration they are (§3.1). They
        // stand exactly where a primitive stands, they are in every other
        // program, and `4core5isizeIE` in every symbol that touches one would be
        // noise. Keyed on the `#lang` tag, never the name, so `core` may still
        // spell them however it likes.
        Ty::Nominal { def, args }
            if args.is_empty()
                && defs
                    .get(*def)
                    .lang
                    .as_ref()
                    .is_some_and(|l| matches!(l.as_str(), "usize" | "isize")) =>
        {
            s.push_str(
                if defs.get(*def).lang.as_ref().unwrap().as_str() == "isize" {
                    "is"
                } else {
                    "us"
                },
            );
        }
        // `N` + the length-prefixed path + the arguments in `I ... E`.
        //
        // Two details here are repairs to `design/lir.md` §7's table, both in
        // service of the one thing a mangled name has to be — injective — and
        // both recorded there:
        //
        // - The **`N`** is what keeps a path from being read as the tail of the
        //   encoding before it. An integer is a letter followed by digits, and a
        //   path component starts with digits, so `i324core3Foo` would be either
        //   `i32` then `core.Foo` or `i324` then something. With `N`, every type
        //   encoding starts with a letter and the ambiguity cannot arise.
        // - The arguments are written `I ... E` **even when there are none**,
        //   because the list is what tells a reader where the path stops.
        //   Without it `N4core6OptionN4core6Option` could be one four-component
        //   path or two two-component ones.
        // A type parameter is only ever reached through an impl's self type (see
        // [`mangle`]); everything instantiated is concrete by then. `G` + its
        // name keeps it from reading as the declaration's canonical path, which
        // passes through the impl's namespace again.
        Ty::Nominal { def, args }
            if args.is_empty() && defs.get(*def).kind == DefKind::TypeParam =>
        {
            s.push('G');
            push_len(s, defs.get(*def).name.as_str());
        }
        Ty::Nominal { def, args } => {
            s.push('N');
            let d = defs.get(*def);
            let path = if d.canonical.is_empty() {
                vec![d.name.clone()]
            } else {
                d.canonical.clone()
            };
            for seg in &path {
                push_len(s, seg.as_str());
            }
            s.push('I');
            for a in args {
                push_ty(s, defs, a);
            }
            s.push('E');
        }
        Ty::ComptimeInt => s.push_str("Ci"),
        Ty::ComptimeFloat => s.push_str("Cf"),
        Ty::ComptimeStr => s.push_str("Cs"),
        // A spread outlives mono only inside a signature nothing instantiated.
        Ty::Spread(inner) => {
            s.push('S');
            push_ty(s, defs, inner);
        }
        Ty::Var(_) | Ty::Error => s.push('Z'),
    }
}

/// Encode one `const` argument.
///
/// It carries **its type**. A `const` parameter may be any primitive (§5), so
/// `K3` would be ambiguous between `3usize` and `3u8`, and those are different
/// instantiations.
///
/// A numeric value is prefixed `p` or `n` for its sign. The `n` is
/// `design/lir.md` §7's, and for its reason: `-` is not safe in every object
/// format. The `p` is the repair that makes the encoding injective — a width is
/// digits and a value is digits, so `Ku167` would be `u16` at `7` or `u167` at
/// nothing. One letter between them settles it, and the sign has to be written
/// anyway.
fn push_const(s: &mut String, defs: &DefTable, k: &Const) {
    s.push('K');
    match k {
        // A width is a bare `u16` and carries no type of its own (§3.1); it is
        // spelled as one here because that is the type a program writes it at.
        Const::Width(n) => {
            s.push_str("u16p");
            s.push_str(&n.to_string());
        }
        Const::Value(a) => {
            let ConstArg { ty, value } = &**a;
            push_ty(s, defs, ty);
            match value {
                ConstValue::Int(n) => {
                    if n.sign() == num_bigint::Sign::Minus {
                        s.push('n');
                        s.push_str(&(-n).to_string());
                    } else {
                        s.push('p');
                        s.push_str(&n.to_string());
                    }
                }
                ConstValue::Bool(b) => s.push(if *b { '1' } else { '0' }),
                ConstValue::Char(c) => {
                    s.push('p');
                    s.push_str(&(*c as u32).to_string());
                }
                ConstValue::Float(f) => {
                    s.push('p');
                    s.push_str(&f.to_bits().to_string());
                }
                // An aggregate is not an admissible `const` argument (§5), so
                // reaching here is a defect. `Z` keeps the symbol injective
                // among the values that do arrive rather than inventing one.
                _ => s.push('Z'),
            }
        }
        Const::Param(d) => {
            s.push('G');
            push_len(s, defs.get(*d).name.as_str());
        }
        _ => s.push('Z'),
    }
}

/// The member of `base` named `name`: its name as a field, its def, and its
/// type. `None` when `base` is not a struct or tuple with one.
fn member_of(
    linked: &Linked,
    layouts: &super::layout::Layouts<'_>,
    base: &Ty,
    name: &str,
) -> Option<(Symbol, Option<DefId>, Ty)> {
    if let Ty::Tuple(elems) = base {
        let i: usize = name.parse().ok()?;
        return Some((Symbol::new(name), None, elems.get(i)?.clone()));
    }
    if let Ty::Struct(fields) = base {
        return fields
            .iter()
            .find(|(n, _)| n.as_str() == name)
            .map(|(n, t)| (n.clone(), None, t.clone()));
    }
    let Ty::Nominal { def, .. } = base else {
        return None;
    };
    let Some(super::TypeDefKind::Struct { members }) = linked.ty(*def).map(|t| &t.kind) else {
        return None;
    };
    let types = layouts.member_types(base)?;
    members
        .iter()
        .zip(types)
        .find(|(m, _)| m.name.as_str() == name)
        .map(|(m, (_, t))| (m.name.clone(), m.def, t))
}

/// The type a body reached from a value of the concrete type `ty` through
/// `path`, in one copy (see [`Ty::Deferred`]): `None` when a step is not there.
fn walk_steps(
    linked: &Linked,
    layouts: &super::layout::Layouts<'_>,
    lookup: &dyn PerCopy,
    mut ty: Ty,
    path: &[MemberStep],
) -> Option<Ty> {
    for step in path {
        ty = match step {
            MemberStep::Field(field) => {
                member_of(linked, layouts, &strip_ptrs(&ty), field.as_str())?.2
            }
            // What a method generic beyond its receiver returns is known from
            // the generic arguments the call wrote; one it infers from the
            // arguments must not return a type that depends on them (see
            // `Fixer::call`).
            MemberStep::Method(method, targs) => match lookup.method(linked, &ty, method) {
                Ok(found) => match found.sig {
                    Ty::Func { ret, .. } => {
                        let ret = subst_own(&found.own, targs, &ret);
                        if mentions_any(&ret, &found.own) {
                            return None;
                        }
                        ret
                    }
                    _ => return None,
                },
                Err(_) => return None,
            },
            // A built-in sequence's index is a `usize` (see
            // `Fixer::builtin_index`).
            MemberStep::Param { method, index: 0 }
                if matches!(method.as_str(), "index" | "index_mut")
                    && matches!(strip_ptrs(&ty), Ty::Array { .. } | Ty::Slice { .. }) =>
            {
                lookup.usize_ty()?
            }
            // The receiver is the signature's first parameter.
            // A parameter of a type the method is generic over is known only
            // once the call is (see `Fixer::call`).
            MemberStep::Param { method, index } => {
                // An index is the `Index` (`IndexMut`) impl's (see
                // `Fixer::call`).
                let only = match method.as_str() {
                    "index" | "index_mut" => lookup.lang_def(method.as_str()),
                    _ => None,
                };
                let found = lookup
                    .method_of(linked, &ty, method, only)
                    .or_else(|_| lookup.method(linked, &ty, method))
                    .ok()?;
                match found.sig {
                    Ty::Func { params, .. } => {
                        let param = params.get(index + 1)?.clone();
                        if mentions_any(&param, &found.own) {
                            return None;
                        }
                        param
                    }
                    _ => return None,
                }
            }
            MemberStep::Assoc { trait_def, name } => {
                lookup.assoc(linked, &strip_ptrs(&ty), *trait_def, name)?
            }
        };
    }
    Some(ty)
}
