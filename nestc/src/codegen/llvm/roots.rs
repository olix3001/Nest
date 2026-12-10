//! The shadow stack: LIR's safepoint live sets, lowered to frames a precise
//! collector walks (`docs/src/content/docs/internals/gc.md`, "Decision 1").
//!
//! A function with a [`GcFrame`] gets one more `alloca` in its entry block:
//!
//! ```text
//! struct Frame {
//!     prev:  *Frame     // the caller's frame (the old `nest_gc_top`)
//!     map:   *u32       // the frame map of the safepoint being waited at
//!     slots: [N]u8      // root storage, word-aligned
//! }
//! ```
//!
//! It is pushed on entry (`nest_gc_top = &frame`) and popped before every
//! return. A trap does not unwind and needs nothing; `nest_guard_run` saves
//! and restores the head around its `longjmp`.
//!
//! At each safepoint, the live **register** roots are copied from their own
//! slots into the frame, the safepoint's frame map is stored in `map`, the
//! call is made, and the roots are copied back ([`Cx::settle`]) — before the
//! call's result is stored, which may itself overwrite one of them. A
//! **memory** root (address taken) lives in the frame for the whole call and
//! every map lists it; it is zeroed on entry with the rest of the frame.
//!
//! A frame map is a descriptor of the slot area (`lir::gc_desc::frame_map`):
//! `size 0 Layout`, offsets relative to `slots`. Identical maps in one module
//! share a global.

use std::collections::{HashMap, HashSet};

use inkwell::AddressSpace;
use inkwell::module::Linkage as LlvmLinkage;
use inkwell::values::{BasicValue, FunctionValue, GlobalValue, PointerValue};

use super::{Cx, FnCx, Result, failed};
use crate::lir::{Function, GcFrame, LocalId, Safepoint, Ty};

/// One function's frame, once emitted.
pub(super) struct Frame<'ctx> {
    /// The frame's `alloca`.
    ptr: PointerValue<'ctx>,
    /// `nest_gc_top`.
    top: GlobalValue<'ctx>,
    /// Where each root's slot starts, in bytes from the start of `slots`.
    offset: HashMap<LocalId, u64>,
    memory: HashSet<LocalId>,
    /// The slot area's size in bytes.
    size: u64,
    /// The register roots copied out at the safepoint being emitted, waiting
    /// to be copied back.
    pending: std::cell::RefCell<Vec<LocalId>>,
}

impl<'ctx> Cx<'ctx, '_> {
    /// Bytes before `slots`: `prev` and `map`.
    fn frame_header(&self) -> u64 {
        2 * self.pointer_bytes
    }

    /// `nest_gc_top`, declared if this unit does not define it.
    fn gc_top(&self) -> GlobalValue<'ctx> {
        let name = crate::lir::entry::GC_TOP;
        if let Some(g) = self.module.get_global(name) {
            return g;
        }
        let g = self
            .module
            .add_global(self.ptr(), Some(AddressSpace::default()), name);
        g.set_linkage(LlvmLinkage::External);
        g
    }

    /// The global holding a frame map, shared between identical ones.
    fn frame_map(&self, words: Vec<u32>) -> PointerValue<'ctx> {
        if let Some(g) = self.frame_maps.borrow().get(&words) {
            return g.as_pointer_value();
        }
        let i32t = self.context.i32_type();
        let values: Vec<_> = words
            .iter()
            .map(|w| i32t.const_int(*w as u64, false))
            .collect();
        let init = i32t.const_array(&values);
        let n = self.frame_maps.borrow().len();
        let g = self.module.add_global(
            init.get_type(),
            Some(AddressSpace::default()),
            &format!("gc.map.{n}"),
        );
        g.set_linkage(LlvmLinkage::Private);
        g.set_constant(true);
        g.set_alignment(4);
        g.set_initializer(&init);
        self.frame_maps.borrow_mut().insert(words, g);
        g.as_pointer_value()
    }

    /// The frame map listing `live` (and every memory root).
    fn map_for(&self, f: &Function, frame: &Frame<'ctx>, live: &[LocalId]) -> PointerValue<'ctx> {
        let mut roots: Vec<(&Ty, u64)> = Vec::new();
        let mut seen = HashSet::new();
        let listed = live
            .iter()
            .filter(|l| frame.offset.contains_key(l))
            .chain(frame.memory.iter());
        for l in listed {
            if seen.insert(*l) {
                roots.push((&f.locals[l.0 as usize].ty, frame.offset[l]));
            }
        }
        roots.sort_by_key(|(_, o)| *o);
        let words = crate::lir::gc_desc::frame_map(
            &self.unit.types,
            self.pointer_bytes,
            frame.size,
            &roots,
        );
        self.frame_map(words)
    }

    /// Allocate, zero and push `f`'s frame, in the entry block where the
    /// builder is. Memory roots move into it: their slots become frame slots,
    /// and a parameter's value is copied over first.
    pub(super) fn frame_enter(
        &self,
        f: &Function,
        spec: &GcFrame,
        slots: &mut [PointerValue<'ctx>],
    ) -> Result<Frame<'ctx>> {
        let w = self.pointer_bytes;
        let header = self.frame_header();
        let mut at = header;
        let mut align = w as u32;
        let mut offset = HashMap::new();
        for l in &spec.roots {
            let ty = &f.locals[l.0 as usize].ty;
            let a = self.align_of(ty).max(1);
            align = align.max(a);
            at = at.div_ceil(a as u64) * a as u64;
            offset.insert(*l, at - header);
            at += self.size_of(ty).max(1);
        }
        let total = at.div_ceil(w) * w;
        let size = total - header;
        let word = self.word();
        let ptr = self
            .builder
            .build_alloca(word.array_type((total / w) as u32), "gc.frame")
            .map_err(failed)?;
        ptr.as_instruction().map(|i| i.set_alignment(align));
        self.builder
            .build_memset(
                ptr,
                align,
                self.context.i8_type().const_zero(),
                word.const_int(total, false),
            )
            .map_err(failed)?;

        let memory: HashSet<LocalId> = spec.memory.iter().copied().collect();
        for l in &spec.roots {
            let i = l.0 as usize;
            let ty = &f.locals[i].ty;
            if memory.contains(l) {
                let slot = self.at(ptr, header + offset[l])?;
                if i < f.params {
                    self.copy(slot, slots[i], ty)?;
                }
                slots[i] = slot;
            } else if i >= f.params {
                // A register root may be live at a safepoint before anything
                // wrote it (liveness is "may be read later"); it must not
                // hand the collector whatever the stack held.
                self.builder
                    .build_store(slots[i], self.zeroed(ty)?)
                    .map_err(failed)?
                    .set_alignment(self.align_of(ty))
                    .map_err(failed)?;
            }
        }

        let frame = Frame {
            ptr,
            top: self.gc_top(),
            offset,
            memory,
            size,
            pending: Default::default(),
        };
        let empty = self.map_for(f, &frame, &[]);
        let top = frame.top.as_pointer_value();
        let prev = self
            .builder
            .build_load(self.ptr(), top, "gc.prev")
            .map_err(failed)?;
        self.builder.build_store(ptr, prev).map_err(failed)?;
        self.builder
            .build_store(self.at(ptr, w)?, empty)
            .map_err(failed)?;
        self.builder.build_store(top, ptr).map_err(failed)?;
        Ok(frame)
    }

    /// Copy one root's bytes, `from` → `to`.
    fn copy(&self, to: PointerValue<'ctx>, from: PointerValue<'ctx>, ty: &Ty) -> Result<()> {
        let align = self.align_of(ty);
        let lty = self.llty(ty)?;
        let v = self.builder.build_load(lty, from, "").map_err(failed)?;
        v.as_instruction_value()
            .map(|i| i.set_alignment(align))
            .transpose()
            .map_err(failed)?;
        self.builder
            .build_store(to, v)
            .map_err(failed)?
            .set_alignment(align)
            .map_err(failed)?;
        Ok(())
    }

    /// Before a call that is a safepoint: copy the live register roots into
    /// the frame and say which map describes it now.
    pub(super) fn frame_spill(&self, fx: &FnCx<'ctx>, f: &Function, sp: &Safepoint) -> Result<()> {
        let Some(frame) = &fx.gc else { return Ok(()) };
        let mut pending = Vec::new();
        for l in &sp.live {
            let Some(off) = frame.offset.get(l) else {
                continue;
            };
            if frame.memory.contains(l) {
                continue;
            }
            let slot = self.at(frame.ptr, self.frame_header() + off)?;
            self.copy(slot, fx.slots[l.0 as usize], &f.locals[l.0 as usize].ty)?;
            pending.push(*l);
        }
        let map = self.map_for(f, frame, &sp.live);
        self.builder
            .build_store(self.at(frame.ptr, self.pointer_bytes)?, map)
            .map_err(failed)?;
        *frame.pending.borrow_mut() = pending;
        Ok(())
    }

    /// Whether a safepoint's roots are still waiting to be copied back.
    pub(super) fn frame_pending(&self, fx: &FnCx<'ctx>) -> bool {
        fx.gc
            .as_ref()
            .is_some_and(|frame| !frame.pending.borrow().is_empty())
    }

    /// After the call: copy the (possibly relocated) roots back into their
    /// slots. A no-op when nothing is pending, so every path that stores a
    /// call's result may call it first.
    pub(super) fn settle(&self, fx: &FnCx<'ctx>, f: &Function) -> Result<()> {
        let Some(frame) = &fx.gc else { return Ok(()) };
        let pending = std::mem::take(&mut *frame.pending.borrow_mut());
        for l in pending {
            let slot = self.at(frame.ptr, self.frame_header() + frame.offset[&l])?;
            self.copy(fx.slots[l.0 as usize], slot, &f.locals[l.0 as usize].ty)?;
        }
        Ok(())
    }

    /// Before a return: `nest_gc_top = frame.prev`.
    pub(super) fn frame_leave(&self, fx: &FnCx<'ctx>) -> Result<()> {
        let Some(frame) = &fx.gc else { return Ok(()) };
        let prev = self
            .builder
            .build_load(self.ptr(), frame.ptr, "gc.prev")
            .map_err(failed)?;
        self.builder
            .build_store(frame.top.as_pointer_value(), prev)
            .map_err(failed)?;
        Ok(())
    }

    #[allow(dead_code)]
    fn unused(&self, _: FunctionValue<'ctx>) {}
}
