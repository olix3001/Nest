//! The description of a type (§12), built once as a compile-time value.
//!
//! `type_info.<T>()` has two readers. A running program reads the description
//! out of read-only data; the const evaluator reads it while the program is
//! compiled — `OFF :: type_info.<S>().members[1].offset`, or the variable of a
//! `comptime for m in type_info.<S>().members`, which is a constant bound to one
//! element. Both want the **same** answer, so there is one builder and it
//! produces a [`ConstValue`]: the evaluator projects members out of it, and
//! lowering writes it into a global with `const_data`, exactly as it writes any
//! other constant.
//!
//! # What the value points at
//!
//! A description is not a tree. `Kind.Ptr(*TypeInfo)` points at another
//! description — possibly its own, for `Node { next: *Node }` — and an
//! attribute's `data` points at the attribute's value. Neither can be written
//! inline, so a description holds two kinds of **compile-time reference**:
//! [`ConstValue::TypeInfo`], the address of a type's description, and
//! [`ConstValue::Frozen`], the address of a read-only copy of a value. They are
//! the comptime heap: data made while compiling that the program can point at
//! because it is frozen into the binary, and that nothing can write to. A
//! description is built lazily through the first kind, which is what keeps a
//! recursive type finite.

use num_bigint::BigInt;

use crate::common::symbol::Symbol;
use crate::sema::def::{DefId, DefTable};
use crate::sema::ty::Ty;

use super::const_eval::ConstValue;
use super::layout::Layouts;
use super::{Linked, TypeDefKind};

/// The parts of the compiler a description is read from.
pub struct Describer<'a> {
    pub defs: &'a DefTable,
    pub linked: &'a Linked,
    pub layouts: &'a Layouts<'a>,
}

impl Describer<'_> {
    /// `type_info.<ty>()`: `core`'s `TypeInfo`, member by member in its
    /// declaration order — `name, size, align, kind, id, members, variants,
    /// attrs`.
    pub fn info(&self, ty: &Ty) -> ConstValue {
        let layout = self.layouts.of(ty).unwrap_or(super::layout::Layout::ZERO);
        let own = match ty {
            Ty::Nominal { def, .. } => Some(*def),
            _ => None,
        };
        ConstValue::Aggregate(vec![
            ConstValue::Str(ty.display(self.defs)),
            int(layout.size),
            int(layout.align),
            self.kind(ty),
            type_id(self.defs, ty),
            ConstValue::Aggregate(self.members(ty)),
            ConstValue::Aggregate(self.variants(ty)),
            ConstValue::Aggregate(self.attrs(own)),
        ])
    }

    /// One `Member` per member of a struct or tuple, in declaration order —
    /// the order every field index is already counted in.
    fn members(&self, ty: &Ty) -> Vec<ConstValue> {
        let members: Vec<(Symbol, Ty)> = match ty {
            // A tuple's positions are members named `0`, `1`, … (§3.3).
            Ty::Tuple(elems) => elems
                .iter()
                .enumerate()
                .map(|(i, e)| (Symbol::new(&i.to_string()), e.clone()))
                .collect(),
            // A `distinct` has a member in its layout and none in its
            // description: it *is* its representation, not a wrapper round it.
            Ty::Nominal { def, .. }
                if matches!(
                    self.linked.ty(*def).map(|t| &t.kind),
                    Some(TypeDefKind::Struct { .. })
                ) =>
            {
                self.layouts.member_types(ty).unwrap_or_default()
            }
            _ => Vec::new(),
        };
        let offsets = match self.layouts.fields(ty) {
            Some(Ok(f)) => f.offsets,
            _ => Vec::new(),
        };
        // A member's own def, where the attributes written on it are.
        let defs_of: Vec<Option<DefId>> = match ty {
            Ty::Nominal { def, .. } => match self.linked.ty(*def).map(|t| &t.kind) {
                Some(TypeDefKind::Struct { members }) => members.iter().map(|m| m.def).collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        members
            .iter()
            .enumerate()
            .map(|(i, (name, mty))| {
                let offset = *offsets.get(i).unwrap_or(&0);
                self.member(name, mty, offset, defs_of.get(i).copied().flatten(), i)
            })
            .collect()
    }

    /// One `Member`: `name, offset, size, kind, id, attrs, index`.
    fn member(
        &self,
        name: &Symbol,
        ty: &Ty,
        offset: u64,
        def: Option<DefId>,
        index: usize,
    ) -> ConstValue {
        let size = self.layouts.of(ty).map(|l| l.size).unwrap_or(0);
        ConstValue::Aggregate(vec![
            ConstValue::Str(name.as_str().to_string()),
            int(offset),
            int(size),
            self.kind(ty),
            type_id(self.defs, ty),
            ConstValue::Aggregate(self.attrs(def)),
            int(index as u64),
        ])
    }

    /// The `Variant`s of an enum: `name, tag, payload, tuple, index`.
    ///
    /// A payload member is described as a struct's is, with the two
    /// differences that let `member_ptr` and `member_dyn` take one without
    /// knowing where it came from: the `offset` is from the start of the
    /// **value**, and the `index` counts across every variant of the enum.
    fn variants(&self, ty: &Ty) -> Vec<ConstValue> {
        let Ty::Nominal { def, .. } = ty else {
            return Vec::new();
        };
        let Some(TypeDefKind::Enum { variants }) = self.linked.ty(*def).map(|t| &t.kind) else {
            return Vec::new();
        };
        let layout = match self.layouts.enum_layout(ty) {
            Some(Ok(l)) => Some(l),
            _ => None,
        };
        let payload_at = layout.as_ref().map(|l| l.payload_at).unwrap_or(0);
        let mut flat = 0usize;
        let mut out = Vec::with_capacity(variants.len());
        for (i, v) in variants.iter().enumerate() {
            let members = self.layouts.variant_member_types(ty, i).unwrap_or_default();
            let offsets = layout
                .as_ref()
                .and_then(|l| l.variants.get(i))
                .map(|f| f.offsets.clone())
                .unwrap_or_default();
            let mut payload = Vec::with_capacity(members.len());
            for (j, (mname, mty)) in members.iter().enumerate() {
                let offset = payload_at + *offsets.get(j).unwrap_or(&0);
                let def = v.members.get(j).and_then(|m| m.def);
                payload.push(self.member(mname, mty, offset, def, flat));
                flat += 1;
            }
            out.push(ConstValue::Aggregate(vec![
                ConstValue::Str(v.name.as_str().to_string()),
                // A negative discriminant is its two's-complement pattern,
                // because `Variant.tag` is a `u64`: the pattern a narrower tag
                // member holds too, so `variant_tag` finds it either way.
                ConstValue::Int(BigInt::from(v.tag as u64)),
                ConstValue::Aggregate(payload),
                ConstValue::Bool(v.tuple),
                int(i as u64),
            ]));
        }
        out
    }

    /// The `Attr`s written on `def`: `name, id, data`, where `data` points at
    /// the attribute's value, frozen.
    fn attrs(&self, def: Option<DefId>) -> Vec<ConstValue> {
        let Some(def) = def else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for a in &self.defs.get(def).attrs {
            let ty = Ty::Nominal {
                def: a.def,
                args: Vec::new(),
            };
            // The arguments in the struct's *declaration* order, which is the
            // one thing name resolution could not know.
            let names = self.layouts.member_types(&ty).unwrap_or_default();
            let mut ordered = Vec::with_capacity(names.len());
            for (i, (n, _)) in names.iter().enumerate() {
                let found = a
                    .args
                    .iter()
                    .find(|(an, _)| an.as_ref() == Some(n))
                    .or_else(|| a.args.get(i).filter(|(an, _)| an.is_none()));
                if let Some((_, v)) = found {
                    ordered.push(v.clone());
                }
            }
            // Resolution checked the count and the names, so a short list is a
            // program that did not type-check: drop the attribute rather than
            // describe a half-written value.
            if ordered.len() != names.len() {
                continue;
            }
            out.push(ConstValue::Aggregate(vec![
                ConstValue::Str(self.defs.get(a.def).name.as_str().to_string()),
                type_id(self.defs, &ty),
                ConstValue::Frozen {
                    value: Box::new(ConstValue::Aggregate(ordered)),
                    ty,
                },
            ]));
        }
        out
    }

    /// Which variant of `core`'s `Kind` `ty` is, with the description of what
    /// it is made of where it is made of something.
    ///
    /// A `distinct` is asked about first: it is the one kind whose answer is
    /// about the declaration rather than the representation.
    fn kind(&self, ty: &Ty) -> ConstValue {
        let variant = |name: &str, payload| ConstValue::Variant {
            name: Symbol::new(name),
            payload,
        };
        let info = |t: &Ty| ConstValue::TypeInfo(t.clone());
        if let Ty::Nominal { def, .. } = ty
            && matches!(
                self.linked.ty(*def).map(|t| &t.kind),
                Some(TypeDefKind::Distinct { .. })
            )
            && let Some((_, repr)) = self
                .layouts
                .member_types(ty)
                .and_then(|ms| ms.into_iter().next())
        {
            return variant("Distinct", vec![info(&repr)]);
        }
        match ty {
            Ty::Ptr { inner, .. } => variant("Ptr", vec![info(inner)]),
            Ty::Slice { inner, .. } => variant("Slice", vec![info(inner)]),
            Ty::Array { len, inner, .. } => {
                variant("Array", vec![int(len.value().unwrap_or(0)), info(inner)])
            }
            Ty::Void => variant("Void", vec![]),
            Ty::Never => variant("Never", vec![]),
            Ty::Bool => variant("Bool", vec![]),
            Ty::Char => variant("Char", vec![]),
            Ty::Int { signed: true, .. } => variant("Int", vec![]),
            Ty::Int { signed: false, .. } => variant("Uint", vec![]),
            Ty::Float(_) => variant("Float", vec![]),
            Ty::Tuple(_) => variant("Tuple", vec![]),
            Ty::Func { .. } => variant("Func", vec![]),
            Ty::Dyn { .. } => variant("Dyn", vec![]),
            Ty::Nominal { def, .. } => match self.linked.ty(*def).map(|t| &t.kind) {
                Some(TypeDefKind::Enum { .. }) => variant("Enum", vec![]),
                Some(_) => variant("Struct", vec![]),
                None => variant("Other", vec![]),
            },
            // A type this vocabulary does not name is described as unknown
            // rather than described wrongly.
            _ => variant("Other", vec![]),
        }
    }
}

fn int(n: u64) -> ConstValue {
    ConstValue::Int(BigInt::from(n))
}

/// The identity of `ty`, as `core`'s `TypeId`: a hash of
/// [`super::mono::type_key`], the whole-program string every symbol is mangled
/// from, which is what makes it agree across separately compiled units.
pub fn type_id(defs: &DefTable, ty: &Ty) -> ConstValue {
    let key = super::mono::type_key(defs, ty);
    ConstValue::Int(BigInt::from(fnv1a_128(key.as_bytes())))
}

/// FNV-1a over 128 bits.
///
/// A hash and not a cryptographic one: the input is a type key the compiler
/// generated, and what is wanted is that two different types differ — which
/// 128 bits of any decent mixing gives with a margin nobody has to argue about.
/// The constants are the published ones.
fn fnv1a_128(bytes: &[u8]) -> u128 {
    const OFFSET: u128 = 0x6c62272e07bb014262b821756295c58d;
    const PRIME: u128 = 0x0000000001000000000000000000013b;
    let mut h = OFFSET;
    for &b in bytes {
        h ^= b as u128;
        h = h.wrapping_mul(PRIME);
    }
    h
}
