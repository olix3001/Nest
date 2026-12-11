//! The C boundary and the collector (§11.4, §6.4.1).
//!
//! An address handed to C is an integer to the collector: it keeps nothing
//! alive and pins nothing in place. These checks look at **types only** — no
//! flow analysis — for the places a managed reference turns into one:
//!
//! - **Error**: a managed reference (`*T`, `[]T`, `str`, `dyn`, a closure, or
//!   an aggregate holding one) in an `extern("c")` signature, a declaration's
//!   or a C function pointer's. C takes `c.ptr.<T>` (§11.4).
//! - **Warning**: `c.from_ptr(p)` — the address of a managed object as a raw
//!   pointer, unpinned — and `transmute` of a managed reference to a type that
//!   holds none (an integer, a `c.ptr`). Either is fine for C that neither
//!   keeps the address nor calls back, which `c.from_ptr_unpinned` says
//!   silently; anything else pins the object (`core/mem`'s `pin`).
//!
//! `c.from_ptr` and `c.from_ptr_unpinned` are found by their `#lang` tags, and
//! their own bodies are where the one sanctioned conversion is written. The
//! collector's directory is exempt: its addresses are its own business.

use std::collections::HashSet;

use crate::common::diagnostic::Diagnostic;
use crate::ir::{Expr, ExprKind, Function, Linked, Meta, TypeDefKind};
use crate::sema::def::{DefId, DefTable};
use crate::sema::session::Session;
use crate::sema::ty::Ty;

const FROM_PTR: &str = "c_from_ptr";
const FROM_PTR_UNPINNED: &str = "c_from_ptr_unpinned";

const PIN_IT: &str = "pin it (`mem.pin(p).c_ptr()`), or write `c.from_ptr_unpinned` \
                      for C that neither keeps the address nor calls back";

pub(crate) fn check(session: &mut Session) {
    let lang = |tag: &str| {
        session
            .lang_items
            .get(tag)
            .map(|d| session.defs.resolve_alias(d))
    };
    let from_ptr = lang(FROM_PTR);
    let exempt: HashSet<DefId> = [from_ptr, lang(FROM_PTR_UNPINNED)]
        .into_iter()
        .flatten()
        .collect();
    let collector = crate::lir::lower::CollectorDir::of(
        &session.defs,
        &session.lang_items,
        &session.sources,
    );
    let mut out = Vec::new();
    for f in session.linked.funcs() {
        let Some(file) = session.defs.get(f.def).file else {
            continue;
        };
        if session.is_foreign_file(file)
            || exempt.contains(&f.def)
            || collector
                .as_ref()
                .is_some_and(|d| d.contains(&session.sources, file))
        {
            continue;
        }
        let cx = Cx {
            defs: &session.defs,
            meta: &session.ir_meta,
            linked: &session.linked,
            from_ptr,
            str_def: lang("str"),
        };
        cx.signature(f, &mut out);
        if let Some(body) = &f.body {
            crate::ir::check::block_children(body, &mut |e| cx.expr(e, &mut out));
        }
    }
    session.diagnostics.extend(out);
}

struct Cx<'a> {
    defs: &'a DefTable,
    meta: &'a Meta,
    linked: &'a Linked,
    from_ptr: Option<DefId>,
    str_def: Option<DefId>,
}

impl Cx<'_> {
    /// An `extern("c")` function's parameters and result, and any C function
    /// pointer type written in them.
    fn signature(&self, f: &Function, out: &mut Vec<Diagnostic>) {
        if f.extern_abi.is_none() {
            return;
        }
        let Some(Ty::Func { params, ret, .. }) = self.meta.ty(f.id) else {
            return;
        };
        for (p, ty) in f.params.iter().zip(&params) {
            if let Some(what) = self.managed(ty, &mut Vec::new()) {
                let at = self.meta.span(p.id).or_else(|| self.meta.span(f.id));
                out.push(self.boundary(at, &format!("parameter `{}`", p.name), &what));
            }
        }
        if let Some(what) = self.managed(&ret, &mut Vec::new()) {
            out.push(self.boundary(self.meta.span(f.id), "the result", &what));
        }
    }

    fn boundary(
        &self,
        at: Option<crate::common::source::FileSpan>,
        name: &str,
        what: &str,
    ) -> Diagnostic {
        let mut d = Diagnostic::error(format!(
            "{name} of an `extern(\"c\")` function is {what}, a reference the collector \
             manages: C takes a `c.ptr.<T>` (§11.4)"
        ));
        if let Some(at) = at {
            d = d.with_primary(at, "a managed reference crosses into C here");
        }
        d
    }

    fn expr(&self, e: &Expr, out: &mut Vec<Diagnostic>) {
        match &e.kind {
            ExprKind::Call { callee, .. } => {
                if let ExprKind::Global(def) = callee.kind
                    && Some(self.defs.resolve_alias(def)) == self.from_ptr
                {
                    out.push(self.warn(
                        e,
                        "`c.from_ptr` hands C the address of an object the collector may move \
                         or free",
                    ));
                }
            }
            ExprKind::Intrinsic { name, args } if name.as_str() == "transmute" => {
                if let (Some(arg), Some(to)) = (args.first(), self.meta.ty(e.id))
                    && let Some(from) = self.meta.ty(arg.id)
                    && self.is_reference(&from)
                    && self.managed(&to, &mut Vec::new()).is_none()
                    && !matches!(to, Ty::Error | Ty::Var(_))
                {
                    out.push(self.warn(
                        e,
                        "`transmute` of a managed reference to a type the collector does not \
                         follow: the address may be moved or freed",
                    ));
                }
            }
            _ => {}
        }
        crate::ir::check::children_of(e, &mut |c| self.expr(c, out));
    }

    fn warn(&self, e: &Expr, message: &str) -> Diagnostic {
        let mut d = Diagnostic::warning(message.to_string());
        if let Some(at) = self.meta.span(e.id) {
            d = d.with_primary(at, PIN_IT);
        }
        d
    }

    /// Whether `ty` is itself a reference the collector follows.
    fn is_reference(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Ptr { .. } | Ty::Slice { .. } | Ty::Dyn { .. } => true,
            Ty::Nominal { .. } => self.managed(ty, &mut Vec::new()).is_some(),
            _ => false,
        }
    }

    /// What in `ty` is a managed reference, said for a diagnostic, or `None`.
    fn managed(&self, ty: &Ty, seen: &mut Vec<DefId>) -> Option<String> {
        match ty {
            Ty::Ptr { .. } | Ty::Slice { .. } | Ty::Dyn { .. } => {
                Some(format!("`{}`", ty.display(self.defs)))
            }
            Ty::Array { inner, .. } => self.managed(inner, seen),
            Ty::Tuple(elems) => elems.iter().find_map(|t| self.managed(t, seen)),
            Ty::Struct(fields) => fields.iter().find_map(|(_, t)| self.managed(t, seen)),
            // A C function pointer's own signature is C's too.
            Ty::Func {
                params,
                ret,
                c: true,
            } => params
                .iter()
                .chain(std::iter::once(&**ret))
                .find_map(|t| self.managed(t, seen))
                .map(|what| format!("a C function pointer taking {what}")),
            Ty::Nominal { def, .. } => {
                let def = self.defs.resolve_alias(*def);
                if seen.contains(&def) {
                    return None;
                }
                seen.push(def);
                let found = self.nominal(def, seen);
                seen.pop();
                let name = self.defs.get(def).name.clone();
                found.map(|inner| {
                    if Some(def) == self.str_def {
                        format!("`{name}`")
                    } else {
                        format!("`{name}` (which holds {inner})")
                    }
                })
            }
            _ => None,
        }
    }

    fn nominal(&self, def: DefId, seen: &mut Vec<DefId>) -> Option<String> {
        let td = self.linked.ty(def)?;
        let member_ty = |id| self.meta.ty(id);
        match &td.kind {
            TypeDefKind::Struct { members } => members
                .iter()
                .filter_map(|m| member_ty(m.id))
                .find_map(|t| self.managed(&t, seen)),
            TypeDefKind::Distinct { repr } => {
                member_ty(repr.id).and_then(|t| self.managed(&t, seen))
            }
            TypeDefKind::Enum { variants } => variants
                .iter()
                .flat_map(|v| &v.members)
                .filter_map(|m| member_ty(m.id))
                .find_map(|t| self.managed(&t, seen)),
            _ => None,
        }
    }
}
