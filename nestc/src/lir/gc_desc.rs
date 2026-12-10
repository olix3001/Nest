//! Type descriptors: what the collector is told about each object (§6).
//!
//! A precise collector has to know, for every object it reaches, which of its
//! words are references. The compiler knows — it laid the type out — so every
//! allocation hands the global allocator a **descriptor**: a constant global
//! describing the allocated type, passed as `Allocator.alloc`'s `desc`.
//! `docs/src/content/docs/internals/gc.md` is the design this implements.
//!
//! This pass runs over the whole program once lowering is done, and does one
//! thing: it gives every `new` and `make` its descriptor as a first argument.
//! It is a pass of its own rather than a step of every lowering that emits an
//! allocation because there are several of those (`new`, `make`, slice
//! literals, a promoted local, a shared closure cell), and the type each one
//! allocates is already the destination's.
//!
//! # The encoding
//!
//! A descriptor is a `[N]u32` — portable across pointer widths and byte
//! orders, and readable from Nest as `core.mem.Desc` (its first three words)
//! followed by entries:
//!
//! ```text
//! Desc   := size flags Layout
//!   size   bytes of the object — of one element, for a `make`
//!   flags  bit 0 (ARRAY): a `make`; the object is `count` elements of `size`
//!          bytes, each described by Layout
//! Layout := n Entry{n}
//! Entry  := kind offset [extra]
//!   PTR    0   a `*T`: a base or interior pointer
//!   SLICE  1   a slice's / `str`'s data pointer; its length is the next word,
//!              and a slice of length 0 is not traced
//!   DYN    2   a `dyn`'s data pointer (the vtable after it is not traced)
//!   UNION  3   an enum; `offset` is its tag's. extra:
//!              width nvariants (tag_lo tag_hi Layout){nvariants}
//!              Compare the tag's low `width` bytes with the low bits of
//!              `tag_hi:tag_lo`; a tag no variant matches holds no references.
//!   ARRAY  4   an inline `[len]T`. extra: len stride Layout, whose offsets
//!              are relative to each element
//! ```
//!
//! Offsets are bytes, relative to the start of the object (or of the element,
//! inside a `make` or an ARRAY entry); a UNION's variant entries use the same
//! base as the UNION itself. A type with no references is `size flags 0`, and
//! the collector never scans it. Only variants that hold references are
//! listed.
//!
//! What counts as a reference is what [`super::safepoint`] counts as a root,
//! less the one thing a descriptor can see that a type test cannot: a vtable
//! pointer is never one.

use std::collections::HashMap;

use num_bigint::BigInt;

use super::{
    Base, Callee, Constant, Global, GlobalId, Intrinsic, Linkage, Operand, Origin, Place,
    Projection, StmtKind, Ty, TypeDef, Unit,
};

/// Which root tables a build emits and names (`-C gc=precise`): its own,
/// `_NEroots.<own>`, and — in a program — each library's.
#[derive(Debug, Clone, Default)]
pub struct RootTables {
    /// The package being compiled, or empty for a program's own files.
    pub own: String,
    /// The libraries the program links, each of which emitted its own table.
    pub libraries: Vec<String>,
    /// One of those libraries was built with `-C gc=precise` though this
    /// build is not, so a program still defines what its code refers to.
    pub precise_libraries: bool,
}

/// The descriptor's `flags` bit for a `make`: the object is an array.
pub const ARRAY: u32 = 1;

/// The kind word of each [`Entry`](self) form.
pub mod kind {
    pub const PTR: u32 = 0;
    pub const SLICE: u32 = 1;
    pub const DYN: u32 = 2;
    pub const UNION: u32 = 3;
    pub const ARRAY: u32 = 4;
}

/// Give every `new` and `make` in the program its descriptor, as the first
/// argument.
pub fn annotate(unit: &mut Unit, pointer_bytes: u64) {
    let mut funcs = std::mem::take(&mut unit.funcs);
    let mut index: HashMap<(String, bool), GlobalId> = HashMap::new();
    for f in &mut funcs {
        let locals = &f.locals;
        for b in &mut f.blocks {
            for s in &mut b.stmts {
                let StmtKind::Call {
                    dest: Some(dest),
                    callee: Callee::Intrinsic(which @ (Intrinsic::New | Intrinsic::Make)),
                    args,
                } = &mut s.kind
                else {
                    continue;
                };
                let make = *which == Intrinsic::Make;
                let base = match dest.base {
                    Base::Local(l) => locals.get(l.0 as usize).map(|l| &l.ty),
                    Base::Global(g) => unit.globals.get(g.0 as usize).map(|g| &g.ty),
                };
                let Some(ty) = base.and_then(|b| place_ty(&unit.types, b, dest)) else {
                    continue;
                };
                let Some(object) = allocated(&unit.types, &ty, make) else {
                    continue;
                };
                let id = global(unit, &mut index, &object, make, pointer_bytes);
                args.insert(0, Operand::Const(Constant::Global(id)));
            }
        }
    }
    unit.funcs = funcs;
}

/// The type an allocation into a slot of type `ty` allocates: the pointee of a
/// `new`, the element of a `make`.
fn allocated(types: &[TypeDef], ty: &Ty, make: bool) -> Option<Ty> {
    if !make {
        let Ty::Ptr(inner) = ty else { return None };
        return Some((**inner).clone());
    }
    let Ty::Named(id) = ty else { return None };
    let def = types.get(id.0 as usize)?;
    match &def.members.first()?.ty {
        Ty::Ptr(elem) => Some((**elem).clone()),
        _ => None,
    }
}

/// The descriptor global for `ty`, one per type and form.
fn global(
    unit: &mut Unit,
    index: &mut HashMap<(String, bool), GlobalId>,
    ty: &Ty,
    make: bool,
    pointer_bytes: u64,
) -> GlobalId {
    let key = (key(&unit.types, ty), make);
    if let Some(id) = index.get(&key) {
        return *id;
    }
    let words = encode(&unit.types, ty, make, pointer_bytes);
    let n = unit.globals.len();
    let id = GlobalId(n as u32);
    let name = format!(
        "desc.{}{}",
        if make { "[]" } else { "" },
        name(&unit.types, ty)
    );
    unit.globals.push(Global {
        name,
        symbol: crate::common::symbol::Symbol::new(&format!("_ND{n}")),
        ty: Ty::Array {
            len: words.len() as u64,
            elem: Box::new(Ty::Int {
                bits: 32,
                signed: false,
            }),
        },
        init: Some(Constant::Aggregate(
            words
                .into_iter()
                .map(|w| Constant::Int(BigInt::from(w)))
                .collect(),
        )),
        mutable: false,
        // Nothing names a descriptor, so each unit that allocates the type
        // carries its own copy, like a vtable.
        linkage: Linkage::Internal,
        span: None,
    });
    index.insert(key, id);
    id
}

/// The descriptor of `ty`, as words (the module header has the format).
pub fn encode(types: &[TypeDef], ty: &Ty, make: bool, pointer_bytes: u64) -> Vec<u32> {
    let cx = Cx::new(types, pointer_bytes);
    let size = u32::try_from(cx.size_of(ty)).unwrap_or(u32::MAX);
    let mut out = vec![size, if make { ARRAY } else { 0 }];
    cx.layout(ty, 0, &mut out, 0);
    out
}

/// Shadow-stack frame map: the descriptor of a frame's slot area at one
/// safepoint (`docs/src/content/docs/internals/gc.md`).
///
/// It is a [`encode`]d descriptor in all but name — `size flags Layout` —
/// with `size` the slot area's bytes, `flags` 0, and one set of entries per
/// root (`ty` at byte `offset` of the slot area), so the collector scans a
/// frame exactly as it scans an object.
pub fn frame_map(
    types: &[TypeDef],
    pointer_bytes: u64,
    size: u64,
    roots: &[(&Ty, u64)],
) -> Vec<u32> {
    let cx = Cx::new(types, pointer_bytes);
    let mut out = vec![u32::try_from(size).unwrap_or(u32::MAX), 0, 0];
    let mut n = 0;
    for (ty, offset) in roots {
        n += cx.entries(ty, *offset, &mut out, 0);
    }
    out[2] = n;
    out
}

/// The symbol of a compilation's static root table: `_NEroots.<package>`, with
/// an empty name for a program's own files.
pub fn roots_symbol(package: &str) -> String {
    format!("_NEroots.{package}")
}

/// Emit this compilation's static root table (`_NEroots.<package>`): every
/// `#static` it defines whose type holds a reference, as `(address,
/// descriptor)` pairs, ended by a null pair. Emitted even when empty, because
/// the program's list names it whatever it holds (`super::entry::define_gc`).
pub fn static_roots(unit: &mut Unit, package: &str, pointer_bytes: u64) -> GlobalId {
    let cx_types = unit.types.clone();
    let cx = Cx::new(&cx_types, pointer_bytes);
    let statics: Vec<(GlobalId, Ty)> = unit
        .globals
        .iter()
        .enumerate()
        .filter(|(_, g)| g.linkage == Linkage::External && g.mutable && cx.has_refs(&g.ty, 0))
        .map(|(i, g)| (GlobalId(i as u32), g.ty.clone()))
        .collect();
    let mut index = HashMap::new();
    let mut items = Vec::with_capacity(statics.len() * 2 + 2);
    for (id, ty) in statics {
        let desc = global(unit, &mut index, &ty, false, pointer_bytes);
        items.push(Constant::Global(id));
        items.push(Constant::Global(desc));
    }
    items.push(Constant::Zero);
    items.push(Constant::Zero);
    let id = GlobalId(unit.globals.len() as u32);
    unit.globals.push(Global {
        name: format!("gc.roots.{package}"),
        symbol: crate::common::symbol::Symbol::new(&roots_symbol(package)),
        ty: Ty::Array {
            len: items.len() as u64,
            elem: Box::new(Ty::ptr(Ty::Int {
                bits: 8,
                signed: false,
            })),
        },
        init: Some(Constant::Aggregate(items)),
        mutable: false,
        linkage: Linkage::External,
        span: None,
    });
    id
}

/// The layout half of the encoding, for callers that build descriptors of
/// their own shape (frame maps, static root tables).
pub struct Cx<'a> {
    types: &'a [TypeDef],
    pointer_bytes: u64,
}

/// How deep a layout may nest before the type is taken to be malformed. A type
/// only reaches itself through a pointer, and a descriptor never follows one.
const DEPTH: usize = 64;

impl<'a> Cx<'a> {
    pub fn new(types: &'a [TypeDef], pointer_bytes: u64) -> Self {
        Cx {
            types,
            pointer_bytes,
        }
    }

    fn def(&self, id: super::TypeId) -> Option<&TypeDef> {
        self.types.get(id.0 as usize)
    }

    pub fn size_of(&self, ty: &Ty) -> u64 {
        match ty {
            Ty::Int { bits, .. } | Ty::Float { bits } => (*bits as u64).div_ceil(8),
            Ty::Bool => 1,
            Ty::Ptr(_) | Ty::Func { .. } => self.pointer_bytes,
            Ty::Array { len, elem } => len * self.size_of(elem),
            Ty::Named(id) => self.def(*id).map_or(0, |d| d.layout.size),
            Ty::Void | Ty::Never => 0,
        }
    }

    fn is_vtable(&self, ty: &Ty) -> bool {
        let Ty::Named(id) = ty else { return false };
        matches!(
            self.def(*id).map(|d| &d.origin),
            Some(Origin::Vtable { .. })
        )
    }

    /// `n Entry{n}` for `ty` at `base`.
    pub fn layout(&self, ty: &Ty, base: u64, out: &mut Vec<u32>, depth: usize) {
        let at = out.len();
        out.push(0);
        let n = self.entries(ty, base, out, depth);
        out[at] = n;
    }

    /// Whether `ty` holds a reference a descriptor lists.
    pub fn has_refs(&self, ty: &Ty, depth: usize) -> bool {
        let mut scratch = Vec::new();
        self.entries(ty, 0, &mut scratch, depth) > 0
    }

    /// Push the entries of `ty` at `offset`, and say how many.
    pub fn entries(&self, ty: &Ty, offset: u64, out: &mut Vec<u32>, depth: usize) -> u32 {
        if depth > DEPTH {
            return 0;
        }
        let word = |out: &mut Vec<u32>, v: u64| out.push(u32::try_from(v).unwrap_or(u32::MAX));
        match ty {
            Ty::Ptr(inner) if !self.is_vtable(inner) => {
                out.push(kind::PTR);
                word(out, offset);
                1
            }
            Ty::Array { len, elem } if *len > 0 && self.has_refs(elem, depth + 1) => {
                out.push(kind::ARRAY);
                word(out, offset);
                word(out, *len);
                word(out, self.size_of(elem));
                self.layout(elem, 0, out, depth + 1);
                1
            }
            Ty::Named(id) => {
                let Some(def) = self.def(*id) else { return 0 };
                let member = |i: usize| def.members.get(i).map_or(0, |m| m.offset);
                match &def.origin {
                    Origin::Slice => {
                        out.push(kind::SLICE);
                        word(out, offset + member(0));
                        1
                    }
                    Origin::Dyn { .. } => {
                        out.push(kind::DYN);
                        word(out, offset + member(0));
                        1
                    }
                    Origin::Enum { variants } => {
                        let traced: Vec<_> = variants
                            .iter()
                            .filter(|v| self.has_refs(&Ty::Named(v.ty), depth + 1))
                            .collect();
                        if traced.is_empty() {
                            return 0;
                        }
                        let (Some(tag), Some(payload)) = (def.members.first(), def.members.get(1))
                        else {
                            return 0;
                        };
                        out.push(kind::UNION);
                        word(out, offset + tag.offset);
                        word(out, self.size_of(&tag.ty));
                        word(out, traced.len() as u64);
                        for v in traced {
                            let bits = v.tag as u64;
                            out.push(bits as u32);
                            out.push((bits >> 32) as u32);
                            self.layout(&Ty::Named(v.ty), offset + payload.offset, out, depth + 1);
                        }
                        1
                    }
                    _ => def
                        .members
                        .iter()
                        .map(|m| self.entries(&m.ty, offset + m.offset, out, depth + 1))
                        .sum(),
                }
            }
            _ => 0,
        }
    }
}

/// A type's identity, for sharing one descriptor between allocations of it.
fn key(types: &[TypeDef], ty: &Ty) -> String {
    match ty {
        Ty::Named(id) => types
            .get(id.0 as usize)
            .map_or_else(|| format!("#{}", id.0), |d| d.key.clone()),
        Ty::Ptr(inner) => format!("*{}", key(types, inner)),
        Ty::Array { len, elem } => format!("[{len}]{}", key(types, elem)),
        other => format!("{other:?}"),
    }
}

/// How a dump names a type's descriptor.
fn name(types: &[TypeDef], ty: &Ty) -> String {
    match ty {
        Ty::Int { bits, signed } => format!("{}{bits}", if *signed { "i" } else { "u" }),
        Ty::Float { bits } => format!("f{bits}"),
        Ty::Bool => "bool".to_string(),
        Ty::Ptr(inner) => format!("*{}", name(types, inner)),
        Ty::Array { len, elem } => format!("[{len}]{}", name(types, elem)),
        Ty::Func { .. } => "func".to_string(),
        Ty::Named(id) => types
            .get(id.0 as usize)
            .map_or_else(|| format!("#{}", id.0), |d| d.name.clone()),
        Ty::Void => "void".to_string(),
        Ty::Never => "never".to_string(),
    }
}

/// The type of `place`, whose base local has type `base`.
pub(super) fn place_ty(types: &[TypeDef], base: &Ty, place: &Place) -> Option<Ty> {
    let mut ty = base.clone();
    for p in &place.projection {
        ty = match (p, &ty) {
            (Projection::Field { index, .. }, Ty::Named(id)) => types
                .get(id.0 as usize)?
                .members
                .get(*index as usize)?
                .ty
                .clone(),
            (Projection::Index(_), Ty::Array { elem, .. }) => (**elem).clone(),
            (Projection::Index(_) | Projection::Deref, Ty::Ptr(inner)) => (**inner).clone(),
            (Projection::Cast(id), _) => Ty::Named(*id),
            _ => return None,
        };
    }
    Some(ty)
}

/// A human-readable rendering of a descriptor's words, for tests and dumps.
pub fn describe(words: &[u32]) -> String {
    fn layout(w: &[u32], i: &mut usize, out: &mut Vec<String>) {
        let n = w[*i];
        *i += 1;
        for _ in 0..n {
            let (k, off) = (w[*i], w[*i + 1]);
            *i += 2;
            match k {
                kind::PTR => out.push(format!("ptr@{off}")),
                kind::SLICE => out.push(format!("slice@{off}")),
                kind::DYN => out.push(format!("dyn@{off}")),
                kind::UNION => {
                    let (width, nv) = (w[*i], w[*i + 1]);
                    *i += 2;
                    let mut vs = Vec::new();
                    for _ in 0..nv {
                        let tag = (w[*i] as u64) | ((w[*i + 1] as u64) << 32);
                        *i += 2;
                        let mut inner = Vec::new();
                        layout(w, i, &mut inner);
                        vs.push(format!("{tag}: [{}]", inner.join(", ")));
                    }
                    out.push(format!("union@{off}/{width} {{ {} }}", vs.join("; ")));
                }
                kind::ARRAY => {
                    let (len, stride) = (w[*i], w[*i + 1]);
                    *i += 2;
                    let mut inner = Vec::new();
                    layout(w, i, &mut inner);
                    out.push(format!("array@{off} {len}x{stride} [{}]", inner.join(", ")));
                }
                other => out.push(format!("?{other}@{off}")),
            }
        }
    }
    let mut i = 2;
    let mut out = Vec::new();
    layout(words, &mut i, &mut out);
    format!(
        "size {}{}: [{}]",
        words[0],
        if words[1] & ARRAY != 0 { " array" } else { "" },
        out.join(", ")
    )
}
