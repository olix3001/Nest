//! `comptime for`, `comptime if`, `comptime match` and `v.[m]` (§6.14):
//! expanded during name resolution, before anything is typed.
//!
//! # Why here
//!
//! Each form is a decision about **which program exists**: how many copies of
//! a loop body, which branch of an `if`. Everything from inference on types
//! the program that exists, so the decision has to be made before it — and a
//! decision made here means a dead branch is never resolved, never typed and
//! never reported on, and each copy of an unrolled body is typed on its own,
//! which is the whole point of unrolling: `[i]u8` is a different type in each
//! copy, and `v.[m]` is a different field.
//!
//! Resolution is also the first stage that can read the values involved — a
//! constant's right-hand side, a struct's members — because it is the first one
//! that knows what a name refers to. So the iterable, the condition and the
//! scrutinee are resolved first, then evaluated here by a small evaluator over
//! the resolved tree ([`CtValue`]), and only then is the form replaced.
//!
//! # What a copy is
//!
//! A `comptime for` is parsed again from its own tokens once per value (see
//! [`Parser::reparse_for`]): every stage stamps defs onto the nodes it walks,
//! so a copy of a *tree* would share its bindings, and the tokens are the one
//! copy of a body that shares nothing. Each copy becomes a block binding the
//! loop variable to a `#comptime` constant — its literal where the value is a
//! scalar, the element of the iterable otherwise — followed by the body. Being
//! a constant is what lets the body use it where only a constant will do: a
//! scalar in a type, and a member's description in a `::` constant, where the
//! const evaluator reads `m.offset` out of the description it builds for
//! `type_info` (`ir::reflect`). The local items of each copy are collected then
//! (see [`collect_fragment`]), since collection never looked inside the form.
//!
//! # Limits
//!
//! The evaluator reads literals, constants — in any file already resolved, and
//! those a precompiled library recorded, `core`'s `OS`, `ARCH` and `PROFILE`
//! among them — arithmetic, comparisons and logic, array literals, and
//! `type_info.<T>().members` / `.variants` of a **named** struct or enum,
//! library ones included. What needs types is out of its reach: a call
//! (`size_of`, a `#const` function), a generic parameter, and the layout half
//! of a description (`m.offset`) are answered by the const evaluator, which
//! runs on typed code.
//!
//! # Forms decided later
//!
//! A `comptime if` or `comptime match` whose condition needs types — and reads
//! no run-time value — is not expanded here. It is kept, marked
//! [`ComptimeBranch`](crate::ir::ComptimeBranch), with every part resolved
//! (see [`Resolver::defer`]): inference types each branch with the generic
//! parameters opaque, and monomorphization evaluates the condition in each
//! instantiation and keeps only the branch it chooses. Generic bodies are typed
//! once and a library carries IR rather than source, so a decision that
//! depends on `T` can only be made on the IR, once `T` is known.
//!
//! A `comptime for` whose sequence needs types is kept the same way (see
//! [`Resolver::defer_loop`]), but its body is not copied here: it is resolved
//! once, with the loop variable a [`DefKind::ConstParam`] of its own, typed
//! once with that parameter opaque — like a `<const N>` — and lowered to a
//! [`ComptimeLoop`](crate::ir::ComptimeLoop). Monomorphization evaluates the
//! sequence per instantiation and makes one copy of the body per value, the
//! parameter substituted by it — written as a literal where it is a scalar,
//! and carried as its value otherwise (a member's description). Over the
//! members of a generic parameter, `v.[m]` stays an index node marked
//! [`MemberSelect`]: inference gives it an opaque type
//! ([`Ty::Deferred`](crate::sema::ty::Ty::Deferred)) and each copy reads the
//! concrete member (see `ir::mono`).

use num_bigint::BigInt;

use super::super::collect::{CollectScope, collect_fragment};
use super::super::def::DirectiveArg;
use super::*;
use crate::common::span::Span;
use crate::ir::const_eval::ConstValue;
use crate::parser::ast::{
    BinOp, CompositeBody, Comptime, Lit, MemberSelect, RangeKind, StructKind, UnOp,
};
use crate::parser::parse::Parser;
use crate::sema::decl::{ConstTy, Decl};
use crate::sema::ty::Ty;

/// A value known while the program is compiled, as this stage reads it.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum CtValue {
    Int(BigInt),
    Bool(bool),
    Char(char),
    Str(String),
    /// An enum variant with no payload, by name.
    Variant(Symbol),
    /// One element of `type_info.<T>().members`: the member's name and its
    /// position in declaration order.
    Member {
        name: Symbol,
        index: usize,
    },
    /// One element of `type_info.<T>().variants`.
    VariantInfo {
        name: Symbol,
        index: usize,
    },
    Array(Vec<CtValue>),
}

impl CtValue {
    fn describe(&self) -> String {
        match self {
            CtValue::Int(n) => n.to_string(),
            CtValue::Bool(b) => b.to_string(),
            CtValue::Char(c) => format!("{c:?}"),
            CtValue::Str(s) => format!("{s:?}"),
            CtValue::Variant(n) => format!(".{n}"),
            CtValue::Member { name, .. } => format!("the member `{name}`"),
            CtValue::VariantInfo { name, .. } => format!("the variant `{name}`"),
            CtValue::Array(_) => "an array".into(),
        }
    }

    /// The literal standing for a scalar value, or `None` for one a literal
    /// cannot write.
    fn literal(&self) -> Option<Lit> {
        Some(match self {
            CtValue::Int(n) => Lit::Int(n.clone()),
            CtValue::Bool(b) => Lit::Bool(*b),
            CtValue::Char(c) => Lit::Char(*c),
            CtValue::Str(s) => Lit::Str(s.clone()),
            _ => return None,
        })
    }
}

type Eval = Result<CtValue, String>;

impl Resolver<'_> {
    /// Expand `id` if it is a `comptime` form or a `v.[m]`, returning whether it
    /// was one (and has been resolved as what it became).
    pub(super) fn expand_comptime(&mut self, id: NodeId, kind: &NodeKind) -> bool {
        match kind {
            NodeKind::Index { base, index } if self.ast.meta::<MemberSelect>(id).is_some() => {
                self.member_select(id, *base, *index);
                true
            }
            NodeKind::For { .. } | NodeKind::If { .. } | NodeKind::MatchExpr { .. } => {
                let Some(ct) = self.ast.meta::<Comptime>(id) else {
                    return false;
                };
                let scope = self.ast.meta::<CollectScope>(id).map(|s| s.0);
                match kind.clone() {
                    NodeKind::For { iter, .. } => self.unroll(id, iter, ct, scope),
                    NodeKind::If { cond, then, els } => {
                        self.resolve_node(cond);
                        let value = match self.eval(cond) {
                            Err(e) => match self.classify(cond, e) {
                                Ok(()) => {
                                    let parts: Vec<NodeId> =
                                        Some(then).into_iter().chain(els).collect();
                                    self.defer(id, &parts, scope);
                                    return true;
                                }
                                Err(e) => Err(e),
                            },
                            Ok(v) => Ok(v),
                        };
                        let chosen = match value {
                            Ok(CtValue::Bool(true)) => {
                                els.into_iter().for_each(|e| self.discard(e));
                                Some(then)
                            }
                            Ok(CtValue::Bool(false)) => {
                                self.discard(then);
                                els
                            }
                            Ok(v) => {
                                self.report(
                                    cond,
                                    format!(
                                        "a `comptime if` condition is a `bool`, found {}",
                                        v.describe()
                                    ),
                                );
                                None
                            }
                            Err((at, e)) => {
                                self.report(at, e);
                                None
                            }
                        };
                        self.discard(cond);
                        // A condition in error chooses nothing, and both
                        // branches are as dead as an untaken one.
                        if chosen.is_none() {
                            self.discard(then);
                            els.into_iter().for_each(|e| self.discard(e));
                        }
                        self.replace_with(id, Vec::new(), chosen, scope);
                    }
                    NodeKind::MatchExpr { scrutinee, arms } => {
                        self.choose_arm(id, scrutinee, &arms, scope)
                    }
                    _ => unreachable!(),
                }
                true
            }
            _ => false,
        }
    }

    /// Replace `id` with a block of `stmts` then `tail`, collect the items of
    /// what survived, and resolve it.
    fn replace_with(
        &mut self,
        id: NodeId,
        stmts: Vec<NodeId>,
        tail: Option<NodeId>,
        scope: Option<DefId>,
    ) {
        // Each part is collected on its own rather than through `id`, which
        // still carries the [`Comptime`] mark that stops collection at it.
        if let Some(scope) = scope {
            for &part in stmts.iter().chain(&tail) {
                let mut serial = self.ct_serial;
                collect_fragment(
                    self.defs,
                    self.lang,
                    self.diags,
                    self.ast,
                    self.file,
                    self.tier,
                    scope,
                    part,
                    &mut serial,
                );
                self.ct_serial = serial;
            }
        }
        self.ast.node_mut(id).kind = NodeKind::Block { stmts, tail };
        self.resolve_node(id);
    }

    // ===< Forms decided per instantiation >===

    /// Whether a condition or scrutinee that failed to evaluate here is one to
    /// decide later: `Ok` when it needs only types — a call (`size_of.<T>()`, a
    /// `#const` function), a generic parameter, a member's layout — and reads
    /// no run-time value; otherwise the error to report, and where.
    fn classify(&self, node: NodeId, e: String) -> Result<(), (NodeId, String)> {
        let needs_types = e == CALL || e == GENERIC || e == GENERIC_MEMBERS || e.contains(LAYOUT);
        if !needs_types {
            return Err((node, e));
        }
        match self.runtime_leaf(node) {
            Some(leaf) => Err((leaf, NOT_COMPTIME.into())),
            None => Ok(()),
        }
    }

    /// A part of `node` that names a run-time value: a local variable, a
    /// parameter or a `#static` region.
    fn runtime_leaf(&self, node: NodeId) -> Option<NodeId> {
        if matches!(
            self.ast.node(node).kind,
            NodeKind::Path { .. } | NodeKind::FieldAccess { .. }
        ) && let Some(Resolution::Def(d)) = self.ast.meta::<Resolution>(node)
        {
            let def = self.defs.get(self.defs.resolve_alias(d));
            if matches!(def.kind, DefKind::Local | DefKind::Param)
                || (def.kind == DefKind::Const && def.mutable)
            {
                return Some(node);
            }
            return None;
        }
        self.ast
            .children(node)
            .into_iter()
            .find_map(|c| self.runtime_leaf(c))
    }

    /// Keep the form `id` whose condition or scrutinee needs types: every part
    /// is resolved — and later typed — as it stands, and monomorphization keeps
    /// the one part each instantiation chooses (see `ir::mono`).
    fn defer(&mut self, id: NodeId, parts: &[NodeId], scope: Option<DefId>) {
        self.ast.set_meta(id, crate::ir::ComptimeBranch);
        if let Some(scope) = scope {
            for &part in parts {
                let mut serial = self.ct_serial;
                collect_fragment(
                    self.defs,
                    self.lang,
                    self.diags,
                    self.ast,
                    self.file,
                    self.tier,
                    scope,
                    part,
                    &mut serial,
                );
                self.ct_serial = serial;
            }
        }
        for &part in parts {
            let kind = self.ast.node(part).kind.clone();
            match kind {
                // What an arm binds — the scrutinee, or a variant's payload —
                // is a compile-time constant of each copy that keeps the arm,
                // a `const` parameter of its own like a `comptime for`
                // variable: usable as an array length, a generic argument, or
                // in another `comptime` form.
                NodeKind::MatchArm { pattern, body, .. } => {
                    self.push_scope();
                    self.bind_constants(pattern);
                    self.resolve_node(body);
                    self.pop_scope();
                }
                _ => self.resolve_node(part),
            }
        }
    }

    /// Bind the names an arm of a `comptime match` decided per instantiation
    /// introduces, each a `const` parameter (see [`Resolver::defer`]).
    fn bind_constants(&mut self, pattern: NodeId) {
        let kind = self.ast.node(pattern).kind.clone();
        match kind {
            NodeKind::BindingPat { name, mutable } => {
                if mutable {
                    self.report(
                        pattern,
                        format!(
                            "`{name}` is a compile-time constant of each copy of this \
                             `comptime match`, so it cannot be `mut`: copy it into a \
                             `let mut` in the arm"
                        ),
                    );
                }
                self.introduce(name, DefKind::ConstParam, pattern)
            }
            NodeKind::VariantPat {
                args: crate::parser::ast::VariantPatArgs::Tuple(elems),
                ..
            } => {
                for e in elems {
                    self.bind_constants(e);
                }
            }
            // `.V { a, b: p }`: each field, shorthand or with a pattern of its
            // own, binds a constant like a positional payload does.
            NodeKind::VariantPat {
                args: crate::parser::ast::VariantPatArgs::Record { fields, .. },
                ..
            } => {
                for f in fields {
                    let kind = self.ast.node(f).kind.clone();
                    if let NodeKind::FieldPat {
                        name,
                        pattern,
                        mutable,
                    } = kind
                    {
                        match pattern {
                            Some(p) => self.bind_constants(p),
                            None => {
                                if mutable {
                                    self.report(
                                        f,
                                        format!(
                                            "`{name}` is a compile-time constant of each copy \
                                             of this `comptime match`, so it cannot be `mut`: \
                                             copy it into a `let mut` in the arm"
                                        ),
                                    );
                                }
                                self.introduce(name, DefKind::ConstParam, f)
                            }
                        }
                    }
                }
            }
            NodeKind::OrPat { alternatives } => {
                for a in alternatives {
                    self.bind_constants(a);
                }
            }
            _ => {}
        }
    }

    // ===< comptime for >===

    fn unroll(&mut self, id: NodeId, iter: NodeId, ct: Comptime, scope: Option<DefId>) {
        self.resolve_node(iter);
        let values = match self.sequence(iter) {
            Err(e) => match self.classify(iter, e) {
                Ok(()) => return self.defer_loop(id, scope),
                Err(e) => Err(e),
            },
            Ok(v) => Ok(v),
        };
        // The loop as first parsed is replaced by its copies.
        let parsed = self.ast.node(id).kind.clone();
        if let NodeKind::For { pattern, body, .. } = parsed {
            self.discard(pattern);
            self.discard(body);
        }
        self.discard(iter);
        let values = match values {
            Ok(v) => v,
            Err((at, e)) => {
                self.report(at, e);
                return self.replace_with(id, Vec::new(), None, None);
            }
        };
        let Some(tokens) = ct.tokens else {
            return self.replace_with(id, Vec::new(), None, None);
        };
        let mut copies = Vec::with_capacity(values.len());
        for (i, value) in values.into_iter().enumerate() {
            let fresh = Parser::reparse_for(&tokens, self.file, self.ast);
            let NodeKind::For {
                pattern,
                iter: it,
                body,
            } = self.ast.node(fresh).kind.clone()
            else {
                unreachable!("a `comptime for` parses again as a `for`");
            };
            let span = self.ast.node(body).span;
            // The `for` node of the copy is only the wrapper its parts came in.
            self.ast.node_mut(fresh).kind = empty();
            self.ct_binds.insert(pattern, value.clone());
            // The variable is a `#comptime` constant, so the body may use it
            // where only a constant will do — an array length, a generic
            // argument, a `::` constant, another `comptime` form.
            let rhs = match value.literal() {
                // A scalar is written as its literal.
                Some(lit) => {
                    self.discard(it);
                    self.alloc(span, NodeKind::Lit(lit))
                }
                // Anything else is the element itself, read out of the
                // iterable the copy was parsed with. A member's description is
                // a value the const evaluator builds (§12), so `m.offset` is a
                // number while compiling, and its name — what `v.[m]` needs —
                // is in `ct_binds` either way.
                None => {
                    let index = self.alloc(span, NodeKind::Lit(Lit::Int(BigInt::from(i))));
                    self.alloc(span, NodeKind::Index { base: it, index })
                }
            };
            let bind = self.alloc(span, NodeKind::ConstBind { pattern, rhs });
            let directive = self.alloc(
                span,
                NodeKind::Directive {
                    name: Symbol::new("comptime"),
                    args: Vec::new(),
                },
            );
            let bind = self.alloc(
                span,
                NodeKind::Decl {
                    attrs: Vec::new(),
                    directives: vec![directive],
                    item: bind,
                },
            );
            copies.push(self.alloc(
                span,
                NodeKind::Block {
                    stmts: vec![bind, body],
                    tail: None,
                },
            ));
        }
        self.replace_with(id, copies, None, scope);
    }

    /// Keep the `comptime for` `id` whose sequence needs types: its body is
    /// resolved — and later typed and lowered — once, with the loop variable a
    /// `const` parameter of its own, and monomorphization makes one copy of it
    /// per value (see `ir::mono`).
    fn defer_loop(&mut self, id: NodeId, scope: Option<DefId>) {
        let NodeKind::For { pattern, body, .. } = self.ast.node(id).kind.clone() else {
            return;
        };
        self.ast.set_meta(id, crate::ir::ComptimeBranch);
        if let Some(scope) = scope {
            let mut serial = self.ct_serial;
            collect_fragment(
                self.defs,
                self.lang,
                self.diags,
                self.ast,
                self.file,
                self.tier,
                scope,
                body,
                &mut serial,
            );
            self.ct_serial = serial;
        }
        self.push_scope();
        let kind = self.ast.node(pattern).kind.clone();
        match kind {
            NodeKind::BindingPat { name, .. } => self.introduce(name, DefKind::ConstParam, pattern),
            NodeKind::WildcardPat => self.introduce(Symbol::new("_"), DefKind::ConstParam, pattern),
            _ => self.report(
                pattern,
                "a `comptime for` whose sequence needs types binds a name or `_`",
            ),
        }
        self.resolve_node(body);
        self.pop_scope();
    }

    /// The values a `comptime for` iterates.
    fn sequence(&mut self, iter: NodeId) -> Result<Vec<CtValue>, String> {
        let range = self.ast.node(iter).kind.clone();
        if let NodeKind::Range { start, end, kind } = range {
            let (Some(start), Some(end)) = (start, end) else {
                return Err("a `comptime for` range needs both bounds".into());
            };
            let lo = self.eval_int(start)?;
            let hi = self.eval_int(end)?;
            let hi = match kind {
                RangeKind::Closed => hi + 1,
                _ => hi,
            };
            let mut out = Vec::new();
            let mut n = lo;
            // A range that runs backwards is empty, as a `for` over it would be.
            while n < hi {
                out.push(CtValue::Int(n.clone()));
                n += 1;
            }
            return Ok(out);
        }
        match self.eval(iter)? {
            CtValue::Array(items) => Ok(items),
            other => Err(format!(
                "a `comptime for` iterates a range, an array or `type_info.<T>().members`, found {}",
                other.describe()
            )),
        }
    }

    // ===< comptime match >===

    fn choose_arm(&mut self, id: NodeId, scrutinee: NodeId, arms: &[NodeId], scope: Option<DefId>) {
        self.resolve_node(scrutinee);
        let value = match self.eval(scrutinee) {
            Err(e) => self.classify(scrutinee, e).map_err(Err),
            Ok(v) => Err(Ok(v)),
        };
        // `Ok(())` is a scrutinee that needs types: the arms are kept, and the
        // one that applies is chosen per instantiation.
        let value = match value {
            Ok(()) => {
                let parts: Vec<(NodeId, Option<NodeId>)> = arms
                    .iter()
                    .filter_map(|&a| match &self.ast.node(a).kind {
                        NodeKind::MatchArm { pattern, guard, .. } => Some((*pattern, *guard)),
                        _ => None,
                    })
                    .collect();
                for (pattern, guard) in parts {
                    if let Some(g) = guard {
                        self.report(
                            g,
                            "a `comptime match` arm has no guard: nest a `comptime if` in its body",
                        );
                    }
                    if !self.plain_arm(pattern, true) {
                        self.report(
                            pattern,
                            "a `comptime match` arm is a literal, a variant (its payload bound by \
                             name), `_`, a name or an `|` of those",
                        );
                    }
                }
                return self.defer(id, arms, scope);
            }
            Err(v) => v,
        };
        self.discard(scrutinee);
        let value = match value {
            Ok(v) => v,
            Err((at, e)) => {
                self.report(at, e);
                {
                    arms.iter().for_each(|&a| self.discard(a));
                    return self.replace_with(id, Vec::new(), None, None);
                }
            }
        };
        for &arm in arms {
            let NodeKind::MatchArm {
                pattern,
                guard,
                body,
            } = self.ast.node(arm).kind.clone()
            else {
                continue;
            };
            if let Some(g) = guard {
                self.report(
                    g,
                    "a `comptime match` arm has no guard: nest a `comptime if` in its body",
                );
                continue;
            }
            match self.pattern_matches(pattern, &value) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(e) => {
                    self.report(pattern, e);
                    {
                        arms.iter().for_each(|&a| self.discard(a));
                        return self.replace_with(id, Vec::new(), None, None);
                    }
                }
            }
            // An arm that binds the value gets it as a constant, the way a
            // `comptime for` variable is bound.
            let mut stmts = Vec::new();
            let binds = matches!(self.ast.node(pattern).kind, NodeKind::BindingPat { .. });
            if binds && let Some(lit) = value.literal() {
                let span = self.ast.node(pattern).span;
                let rhs = self.alloc(span, NodeKind::Lit(lit));
                let bind = self.alloc(span, NodeKind::ConstBind { pattern, rhs });
                let directive = self.alloc(
                    span,
                    NodeKind::Directive {
                        name: Symbol::new("comptime"),
                        args: Vec::new(),
                    },
                );
                stmts.push(self.alloc(
                    span,
                    NodeKind::Decl {
                        attrs: Vec::new(),
                        directives: vec![directive],
                        item: bind,
                    },
                ));
            }
            // Every other arm is dead, and this one's pattern and guard were
            // only read.
            for &other in arms.iter().filter(|&&a| a != arm) {
                self.discard(other);
            }
            if stmts.is_empty() {
                self.discard(pattern);
            }
            self.ast.node_mut(arm).kind = empty();
            return self.replace_with(id, stmts, Some(body), scope);
        }
        self.report(
            scrutinee,
            format!(
                "no arm of this `comptime match` matches {}",
                value.describe()
            ),
        );
        arms.iter().for_each(|&a| self.discard(a));
        self.replace_with(id, Vec::new(), None, None);
    }

    /// Whether `pattern` is one a `comptime match` arm may be: a literal, a
    /// payload-less variant, `_`, or — at the top only — a name, or an `|` of
    /// the others.
    fn plain_arm(&self, pattern: NodeId, top: bool) -> bool {
        match &self.ast.node(pattern).kind {
            NodeKind::WildcardPat | NodeKind::LitPat(_) => true,
            NodeKind::BindingPat { .. } => top,
            NodeKind::VariantPat {
                args: crate::parser::ast::VariantPatArgs::None,
                ..
            } => true,
            // A variant's payload, bound by name: compile-time constants of
            // each copy, like the scrutinee a name arm binds.
            NodeKind::VariantPat {
                args: crate::parser::ast::VariantPatArgs::Tuple(elems),
                ..
            } => {
                top && elems.iter().all(|&e| {
                    matches!(
                        self.ast.node(e).kind,
                        NodeKind::BindingPat { .. } | NodeKind::WildcardPat
                    )
                })
            }
            // `.V { a, b: c, d: _ }`, the record form of the same.
            NodeKind::VariantPat {
                args: crate::parser::ast::VariantPatArgs::Record { fields, .. },
                ..
            } => {
                top && fields.iter().all(|&f| match &self.ast.node(f).kind {
                    NodeKind::FieldPat { pattern: None, .. } => true,
                    NodeKind::FieldPat {
                        pattern: Some(p), ..
                    } => matches!(
                        self.ast.node(*p).kind,
                        NodeKind::BindingPat { .. } | NodeKind::WildcardPat
                    ),
                    _ => false,
                })
            }
            NodeKind::OrPat { alternatives } => {
                alternatives.iter().all(|&a| self.plain_arm(a, false))
            }
            _ => false,
        }
    }

    fn pattern_matches(&self, pattern: NodeId, value: &CtValue) -> Result<bool, String> {
        Ok(match self.ast.node(pattern).kind.clone() {
            NodeKind::WildcardPat => true,
            NodeKind::BindingPat { .. } => {
                if value.literal().is_none() {
                    return Err(format!(
                        "a `comptime match` arm binds only a number, `bool`, `char` or string, not {}",
                        value.describe()
                    ));
                }
                true
            }
            NodeKind::LitPat(lit) => lit_value(&lit).as_ref() == Some(value),
            NodeKind::OrPat { alternatives } => {
                for a in alternatives {
                    if self.pattern_matches(a, value)? {
                        return Ok(true);
                    }
                }
                false
            }
            NodeKind::VariantPat { name, .. } => *value == CtValue::Variant(name),
            _ => {
                return Err(
                    "a `comptime match` arm is a literal, a variant, `_`, a name or an `|` of those"
                        .into(),
                );
            }
        })
    }

    // ===< v.[m] >===

    fn member_select(&mut self, id: NodeId, base: NodeId, member: NodeId) {
        self.resolve_node(member);
        let name = match self.eval(member) {
            Ok(CtValue::Member { name, .. }) => name,
            Ok(other) => {
                self.report(
                    member,
                    format!(
                        "`v.[m]` selects a member: `m` is a variable of \
                         `comptime for m in type_info.<T>().members`, not {}",
                        other.describe()
                    ),
                );
                return self.resolve_node(base);
            }
            // The variable of a `comptime for` over the members of a generic
            // parameter: which member it selects is known per copy, so the
            // node stays, resolved, and is typed with the member opaque (see
            // `Ty::Deferred`).
            Err(e) if e == GENERIC => {
                return self.resolve_node(base);
            }
            Err(e) => {
                self.report(member, e);
                return self.resolve_node(base);
            }
        };
        self.discard(member);
        // The member of a tuple struct is named by its position (§3.3), and is
        // reached the way `v.0` is.
        self.ast.node_mut(id).kind = match name.as_str().parse::<u64>() {
            Ok(index) => NodeKind::TupleIndex { base, index },
            Err(_) => NodeKind::FieldAccess { base, name },
        };
        self.resolve_node(id);
    }

    // ===< The evaluator >===

    fn eval_int(&mut self, node: NodeId) -> Result<BigInt, String> {
        match self.eval(node)? {
            CtValue::Int(n) => Ok(n),
            other => Err(format!(
                "a `comptime for` range bound is an integer, found {}",
                other.describe()
            )),
        }
    }

    /// The value of a resolved expression in this file.
    fn eval(&self, node: NodeId) -> Eval {
        self.eval_in(self.file, node, 0)
    }

    fn tree(&self, file: FileId) -> Option<&Ast> {
        if file == self.file {
            Some(self.ast)
        } else {
            self.others.get(&file)
        }
    }

    fn eval_in(&self, file: FileId, node: NodeId, depth: usize) -> Eval {
        // A constant defined through itself is reported where it is defined;
        // here it only has to stop.
        if depth > 64 {
            return Err("this value is defined through itself".into());
        }
        let Some(ast) = self.tree(file) else {
            return Err(NOT_COMPTIME.into());
        };
        let kind = ast.node(node).kind.clone();
        let here = |n| self.eval_in(file, n, depth + 1);
        Ok(match kind {
            NodeKind::Lit(lit) => lit_value(&lit).ok_or(NOT_COMPTIME)?,
            NodeKind::Unary { op, operand } => match (op, here(operand)?) {
                (UnOp::Neg, CtValue::Int(n)) => CtValue::Int(-n),
                (UnOp::Not, CtValue::Bool(b)) => CtValue::Bool(!b),
                _ => return Err(NOT_COMPTIME.into()),
            },
            NodeKind::Binary { op, lhs, rhs } => {
                let l = here(lhs)?;
                // `&&` and `||` short-circuit here as they do at run time, so
                // `comptime if N > 0 && 10 / N > 2` is fine at `N = 0`.
                match (op, &l) {
                    (BinOp::And, CtValue::Bool(false)) => return Ok(CtValue::Bool(false)),
                    (BinOp::Or, CtValue::Bool(true)) => return Ok(CtValue::Bool(true)),
                    _ => {}
                }
                binary(op, l, here(rhs)?)?
            }
            NodeKind::VariantLit { name, .. } => CtValue::Variant(name),
            NodeKind::CompositeLit { body, .. } => match body {
                CompositeBody::Positional(items) => {
                    CtValue::Array(items.into_iter().map(here).collect::<Result<Vec<_>, _>>()?)
                }
                CompositeBody::Repeat { value, count } => {
                    let v = here(value)?;
                    let CtValue::Int(n) = here(count)? else {
                        return Err(NOT_COMPTIME.into());
                    };
                    let n = usize::try_from(n).map_err(|_| NOT_COMPTIME.to_string())?;
                    CtValue::Array(vec![v; n])
                }
                _ => return Err(NOT_COMPTIME.into()),
            },
            NodeKind::Path { .. } => match ast.meta::<Resolution>(node) {
                Some(Resolution::Def(d)) => self.eval_def(d, depth)?,
                _ => return Err(NOT_COMPTIME.into()),
            },
            NodeKind::FieldAccess { base, name } => {
                // A path through a namespace (`Mode.fast`, `limits.MAX`) was
                // resolved as a whole.
                if let Some(Resolution::Def(d)) = ast.meta::<Resolution>(node) {
                    return self.eval_def(d, depth);
                }
                if let Some(list) = self.type_info_list(ast, base, &name)? {
                    return Ok(list);
                }
                match (here(base)?, name.as_str()) {
                    (CtValue::Member { name, .. } | CtValue::VariantInfo { name, .. }, "name") => {
                        CtValue::Str(name.as_str().to_string())
                    }
                    (
                        CtValue::Member { index, .. } | CtValue::VariantInfo { index, .. },
                        "index",
                    ) => CtValue::Int(BigInt::from(index)),
                    // The rest of a description is a constant too, but one
                    // that needs the types laid out: a `comptime if` reading it
                    // is decided then, and a `comptime for` cannot wait.
                    (CtValue::Member { .. } | CtValue::VariantInfo { .. }, field) => {
                        return Err(format!(
                            "`.{field}` of a member is known only once types are laid out, \
                             after a `comptime for` is unrolled: its sequence reads a \
                             member's `name` and `index`, and `m.{field}` is a constant \
                             everywhere else, `comptime if` and `comptime match` included"
                        ));
                    }
                    _ => return Err(NOT_COMPTIME.into()),
                }
            }
            NodeKind::Index { base, index } => {
                let (CtValue::Array(items), CtValue::Int(i)) = (here(base)?, here(index)?) else {
                    return Err(NOT_COMPTIME.into());
                };
                usize::try_from(i)
                    .ok()
                    .and_then(|i| items.get(i).cloned())
                    .ok_or("this index is out of bounds")?
            }
            NodeKind::Call { callee, args } if args.is_empty() => {
                // `s.len()` on a string, as `str` spells its length.
                if let NodeKind::FieldAccess { base, name } = ast.node(callee).kind.clone()
                    && name.as_str() == "len"
                {
                    return match here(base)? {
                        CtValue::Str(s) => Ok(CtValue::Int(BigInt::from(s.len()))),
                        CtValue::Array(a) => Ok(CtValue::Int(BigInt::from(a.len()))),
                        _ => Err(NOT_COMPTIME.into()),
                    };
                }
                return Err(CALL.into());
            }
            NodeKind::Call { .. } => return Err(CALL.into()),
            NodeKind::Block {
                stmts,
                tail: Some(t),
            } if stmts.is_empty() => here(t)?,
            // `NAME: T :: value`, a constant with its type written.
            NodeKind::AssocConst {
                default: Some(v), ..
            } => here(v)?,
            _ => return Err(NOT_COMPTIME.into()),
        })
    }

    /// The value of a name: a `comptime for` variable, a variant, or a
    /// constant's right-hand side.
    fn eval_def(&self, d: DefId, depth: usize) -> Eval {
        let d = self.defs.resolve_alias(d);
        let def = self.defs.get(d);
        if def.kind == DefKind::Variant {
            return Ok(CtValue::Variant(def.name.clone()));
        }
        if matches!(def.kind, DefKind::TypeParam | DefKind::ConstParam) {
            return Err(GENERIC.into());
        }
        // A constant of a precompiled library has no tree here; its value is
        // what the library recorded when it was compiled, if it folded then.
        let library = || -> Option<CtValue> {
            let (value, ty) = match self.decls.get(&d)? {
                Decl::Const(c) => (
                    c.value.as_ref()?,
                    match &c.ty {
                        ConstTy::Settled(t) => Some(t),
                        _ => None,
                    },
                ),
                Decl::Assoc(a) => (a.value.as_ref()?, a.ty.as_ref()),
                _ => return None,
            };
            // A struct constant is a list of values too; only an array's
            // type says it is a sequence.
            if matches!(value, ConstValue::Aggregate(_))
                && !matches!(ty, Some(Ty::Array { .. } | Ty::Slice { .. }))
            {
                return None;
            }
            from_const(value)
        };
        let tree = def
            .file
            .zip(def.node)
            .and_then(|(f, n)| Some((f, n, self.tree(f)?)));
        let Some((file, node, ast)) = tree else {
            return library().ok_or_else(|| NOT_COMPTIME.to_string());
        };
        if let Some(v) = self.ct_binds.get(&node) {
            return Ok(v.clone());
        }
        match ast.node(node).kind.clone() {
            NodeKind::ConstBind { pattern, rhs } if def.kind == DefKind::Const => {
                if let Some(v) = self.ct_binds.get(&pattern) {
                    return Ok(v.clone());
                }
                self.eval_in(file, rhs, depth + 1)
            }
            _ => Err(NOT_COMPTIME.into()),
        }
    }

    /// `type_info.<T>().members` or `.variants`, when `base` is the call: the
    /// list, read off `T`'s declaration. `None` when `base` is not that call.
    fn type_info_list(
        &self,
        ast: &Ast,
        base: NodeId,
        field: &Symbol,
    ) -> Result<Option<CtValue>, String> {
        let NodeKind::Call { callee, args } = ast.node(base).kind.clone() else {
            return Ok(None);
        };
        let NodeKind::GenericApply {
            base: f,
            args: targs,
        } = ast.node(callee).kind.clone()
        else {
            return Ok(None);
        };
        if !args.is_empty() || targs.len() != 1 || !self.is_type_info(ast, f) {
            return Ok(None);
        }
        // `S.<i32>` has the members `S` declares.
        let mut ty = targs[0];
        while let NodeKind::GenericApply { base, .. } = ast.node(ty).kind.clone() {
            ty = base;
        }
        let Some(Resolution::Def(d)) = ast.meta::<Resolution>(ty) else {
            return Err("`comptime for` reads the members of a struct or enum named here".into());
        };
        let d = self.defs.resolve_alias(d);
        let def = self.defs.get(d);
        if def.kind == DefKind::TypeParam {
            return Err(match field.as_str() {
                "members" | "variants" => GENERIC_MEMBERS,
                _ => GENERIC,
            }
            .into());
        }
        if matches!(field.as_str(), "members" | "variants")
            && def.file.is_some_and(|f| self.tree(f).is_none())
        {
            return self.library_list(d, field).map(Some);
        }
        let decl = def
            .file
            .zip(def.node)
            .and_then(|(file, node)| {
                let ast = self.tree(file)?;
                match ast.node(node).kind.clone() {
                    NodeKind::ConstBind { rhs, .. } => Some(ast.node(rhs).kind.clone()),
                    _ => None,
                }
            })
            .ok_or_else(|| {
                format!(
                    "the members of `{}` are not readable here: it is not a struct or enum \
                     declared by name",
                    def.name
                )
            })?;
        let Some(defining) = def.file.and_then(|f| self.tree(f)) else {
            return Err(NOT_COMPTIME.into());
        };
        let names: Vec<Symbol> = match (field.as_str(), decl) {
            ("members", NodeKind::StructType { kind, .. }) => match kind {
                StructKind::Record(fields) => fields
                    .iter()
                    .filter_map(|&f| match &defining.node(f).kind {
                        NodeKind::Field { name, .. } => Some(name.clone()),
                        _ => None,
                    })
                    .collect(),
                StructKind::Tuple(elems) => (0..elems.len())
                    .map(|i| Symbol::new(&i.to_string()))
                    .collect(),
                StructKind::Unit => Vec::new(),
            },
            ("variants", NodeKind::EnumType { variants, .. }) => variants
                .iter()
                .filter_map(|&v| match &defining.node(defining.decl_item(v)).kind {
                    NodeKind::Variant { name, .. } => Some(name.clone()),
                    _ => None,
                })
                .collect(),
            // Every other type has no members and no variants (§12).
            ("members" | "variants", _) => Vec::new(),
            _ => return Ok(None),
        };
        Ok(Some(described(field, names)))
    }

    /// `.members` or `.variants` of a type a precompiled library declares,
    /// read from what the library recorded rather than from a tree.
    ///
    /// A struct's member names are in its declaration record. An enum's
    /// variants are its `Variant` defs, which a library keeps in the order
    /// they were collected — declaration order — and loading only shifts.
    fn library_list(&self, d: DefId, field: &Symbol) -> Eval {
        let def = self.defs.get(d);
        let names: Vec<Symbol> = match (field.as_str(), def.kind) {
            ("members", DefKind::Struct) => match self.decls.get(&d) {
                Some(Decl::Type(t)) if !t.tuple.is_empty() => (0..t.tuple.len())
                    .map(|i| Symbol::new(&i.to_string()))
                    .collect(),
                Some(Decl::Type(t)) => t.fields.clone(),
                _ => return Err(NOT_COMPTIME.into()),
            },
            ("variants", DefKind::Enum) => {
                let mut vs: Vec<DefId> = def
                    .ns
                    .members
                    .values()
                    .copied()
                    .filter(|&v| self.defs.get(v).kind == DefKind::Variant)
                    .collect();
                vs.sort();
                vs.into_iter()
                    .map(|v| self.defs.get(v).name.clone())
                    .collect()
            }
            _ => Vec::new(),
        };
        Ok(described(field, names))
    }
}

/// `type_info.<T>().members` or `.variants`, from the names in order.
fn described(field: &Symbol, names: Vec<Symbol>) -> CtValue {
    let member = field.as_str() == "members";
    CtValue::Array(
        names
            .into_iter()
            .enumerate()
            .map(|(index, name)| match member {
                true => CtValue::Member { name, index },
                false => CtValue::VariantInfo { name, index },
            })
            .collect(),
    )
}

impl Resolver<'_> {
    /// Whether `f` names `core.reflect`'s `type_info`, found by its intrinsic
    /// tag rather than its name.
    fn is_type_info(&self, ast: &Ast, f: NodeId) -> bool {
        let Some(Resolution::Def(d)) = ast.meta::<Resolution>(f) else {
            return false;
        };
        let d = self.defs.resolve_alias(d);
        self.defs.get(d).directives.iter().any(|dir| {
            dir.is("intrinsic")
                && matches!(dir.args.first(), Some(DirectiveArg::Str(s)) if s.as_str() == "type_info")
        })
    }

    /// Empty out a subtree that is not part of the program: a dead branch, the
    /// parsed form of an unrolled loop, an expression that was only evaluated.
    ///
    /// Its nodes stay in the arena — nodes are never freed — and several later
    /// passes find their work by scanning the arena rather than walking the
    /// tree (every `func` literal is a body to type). A dead branch was never
    /// resolved, so what such a scan would find there is a body that cannot be
    /// typed; an empty block is something every pass already passes over.
    fn discard(&mut self, node: NodeId) {
        for child in self.ast.children(node) {
            self.discard(child);
        }
        self.ast.node_mut(node).kind = empty();
    }

    fn alloc(&mut self, span: Span, kind: NodeKind) -> NodeId {
        self.ast.alloc(span, self.file, kind)
    }
}

const NOT_COMPTIME: &str = "this is not a value known while compiling: a `comptime` form reads \
     literals, constants, arithmetic, comparisons, arrays and `type_info.<T>().members`";

/// Why a call has no value here, `size_of` and `#const` functions included:
/// they are answered by the const evaluator, which runs on typed code. A
/// `comptime` form over one waits for it (see [`Resolver::classify`]), so this
/// is said only where nothing can wait.
const CALL: &str = "a call has no value here: `size_of`, `type_info.<T>().size` and \
     `#const` functions are evaluated once the program is typed; their results are \
     constants in a `comptime if`, `comptime match` or `comptime for` condition, sequence \
     or value";

/// What every "the layout half of a description" error says, so the error is
/// recognised as one that needs types.
const LAYOUT: &str = "known only once types are laid out";

/// Why a generic parameter has no value here; a form over one waits for its
/// function to be instantiated (see [`Resolver::classify`]).
const GENERIC: &str = "a generic parameter has no value until its function is instantiated";

/// The members of a generic parameter, known once its function is
/// instantiated; a `comptime for` over them waits for that (see
/// [`Resolver::classify`]).
const GENERIC_MEMBERS: &str =
    "the members of a generic parameter are known only once its function is instantiated";

fn empty() -> NodeKind {
    NodeKind::Block {
        stmts: Vec::new(),
        tail: None,
    }
}

fn lit_value(lit: &Lit) -> Option<CtValue> {
    Some(match lit {
        Lit::Int(n) => CtValue::Int(n.clone()),
        Lit::Bool(b) => CtValue::Bool(*b),
        Lit::Char(c) => CtValue::Char(*c),
        Lit::Str(s) => CtValue::Str(s.clone()),
        _ => return None,
    })
}

/// A value a library recorded for one of its constants, as this stage reads
/// it. A float, or anything holding one, has no `comptime` meaning yet.
fn from_const(v: &ConstValue) -> Option<CtValue> {
    Some(match v {
        ConstValue::Int(n) => CtValue::Int(n.clone()),
        ConstValue::Bool(b) => CtValue::Bool(*b),
        ConstValue::Char(c) => CtValue::Char(*c),
        ConstValue::Str(s) => CtValue::Str(s.clone()),
        ConstValue::Variant { name, payload } if payload.is_empty() => {
            CtValue::Variant(name.clone())
        }
        ConstValue::Aggregate(items) => {
            CtValue::Array(items.iter().map(from_const).collect::<Option<_>>()?)
        }
        _ => return None,
    })
}

fn binary(op: BinOp, l: CtValue, r: CtValue) -> Eval {
    use CtValue::*;
    let zero = || "division by zero while compiling".to_string();
    Ok(match (l, r) {
        (Int(a), Int(b)) => match op {
            BinOp::Add => Int(a + b),
            BinOp::Sub => Int(a - b),
            BinOp::Mul => Int(a * b),
            BinOp::Div if b == BigInt::ZERO => return Err(zero()),
            BinOp::Div => Int(a / b),
            BinOp::Rem if b == BigInt::ZERO => return Err(zero()),
            BinOp::Rem => Int(a % b),
            BinOp::BitAnd => Int(a & b),
            BinOp::BitOr => Int(a | b),
            BinOp::BitXor => Int(a ^ b),
            BinOp::Shl => Int(a << usize::try_from(b).map_err(|_| NOT_COMPTIME.to_string())?),
            BinOp::Shr => Int(a >> usize::try_from(b).map_err(|_| NOT_COMPTIME.to_string())?),
            _ => Bool(compare(op, a.cmp(&b))?),
        },
        (Bool(a), Bool(b)) => match op {
            BinOp::And => Bool(a && b),
            BinOp::Or => Bool(a || b),
            _ => Bool(compare(op, a.cmp(&b))?),
        },
        (Char(a), Char(b)) => Bool(compare(op, a.cmp(&b))?),
        (Str(a), Str(b)) => Bool(compare(op, a.cmp(&b))?),
        (a @ Variant(_), b @ Variant(_)) => match op {
            BinOp::Eq => Bool(a == b),
            BinOp::Ne => Bool(a != b),
            _ => return Err(NOT_COMPTIME.into()),
        },
        _ => return Err(NOT_COMPTIME.into()),
    })
}

fn compare(op: BinOp, o: std::cmp::Ordering) -> Result<bool, String> {
    use std::cmp::Ordering::*;
    Ok(match op {
        BinOp::Eq => o == Equal,
        BinOp::Ne => o != Equal,
        BinOp::Lt => o == Less,
        BinOp::Le => o != Greater,
        BinOp::Gt => o == Greater,
        BinOp::Ge => o != Less,
        _ => return Err(NOT_COMPTIME.into()),
    })
}
