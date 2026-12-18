//! DXIL's resource operations lowered to AIR.
//!
//! Ported from `A/dxil/dxil_lower_resources.cpp`: constant buffers, raw, structured and typed
//! buffers, textures (load, store, sample, gather, LOD, dimensions, atomics) and the 64-bit
//! atomics' lock path, through the compile's binding map. GPU efficiency spec E5: a raw or
//! structured buffer load is bounds-checked once for all its components (Metal Shader
//! Converter's form: one that straddles its view's end reads zeros); `DXMT_DXIL_BOUNDS`
//! ([`super::bounds`]) checks each component, or nothing.

use std::collections::VecDeque;

use airconv_ir::binding::TextureKind as Kind;
use rustc_hash::{FxHashMap, FxHashSet};

use super::{
    bounds,
    lower::{Handle, Lowering, const_arg, primitive_bits, unsupported},
    metadata::{self, arg as raw_arg, op_code, resolve_handle},
    types::{EntryInfo, ResourceFlags, op, resource_class, resource_kind, shader_kind},
};
use crate::{
    air::builder::{
        FpBinOp, FpUnOp, Gradient, IntBinOp, Lod, MemFlags, MemoryAccess, Query, SampleAt,
        SampleType, TexelAt, Texture, ThreadScope,
    },
    api::Error,
    dxbc::converter::{
        BufferDescriptor, ConstantBufferDescriptor, SamplerDescriptor, TextureDescriptor, air_kind,
        req,
    },
    llvm::{TyKind, Val, sys},
};

/// The device's 64-bit atomics lock table size in `u32` locks (`kAtomic64Locks`).
///
/// `airconv_public.h:42`, C++ only; no mirror in `abi.rs` yet (lane l's request, X2).
const ATOMIC64_LOCKS: u32 = 1 << 16;
/// The device address space.
const DEVICE: u32 = 1;
/// Same-element `StructuredBuffer` cached pointer metadata attachment.
const MD_STRUCT_ELEM: &[u8] = b"dxmt.struct_elem";
/// Same-block 16-byte coalesced `StructuredBuffer` `<4 x i32>` value metadata attachment.
const MD_STRUCT_VEC4: &[u8] = b"dxmt.struct_vec4";
/// Same-block 8-byte coalesced `StructuredBuffer` `<2 x i32>` value metadata attachment.
const MD_STRUCT_VEC2: &[u8] = b"dxmt.struct_vec2";
/// Shared `TYPED_BUFFER` group base coordinate metadata attachment.
const MD_TYPED_COORD0: &[u8] = b"dxmt.typed_coord0";
/// Shared `RAW_BUFFER` group bounds-check predicate metadata attachment.
const MD_RAW_OK: &[u8] = b"dxmt.raw_ok";

impl<'cx> Lowering<'_, 'cx> {
    /// The resource operations (`LowerResource`).
    ///
    /// # Errors
    ///
    /// `ResolveHandle`'s refusals, the op's refusal, the C++'s other `DXIL:` texts and what the
    /// binding map refuses.
    pub fn lower_resource(&self, opcode: u32, call: Val<'cx>) -> Result<Option<Val<'cx>>, Error> {
        let b = self.b();
        let air = self.air();
        let cx = self.cx();
        let tcx = self.tcx();
        let arg = |i| self.arg(call, i);
        let i32_ty = tcx.int(32);
        if opcode == op::CHECK_ACCESS_FULLY_MAPPED {
            // (71, i32 status): every resource is fully mapped here
            return Ok(Some(b.icmp(sys::INT_NE, arg(1)?, self.int(0))));
        }
        let view = self.handle(call, 1)?;
        let kind = view.resource.kind;
        let structured = kind == resource_kind::STRUCTURED_BUFFER;
        let stride = self.int(view.resource.stride);
        // A structured buffer's element `index`'s byte `offset`, a raw buffer's byte `index`.
        let byte_offset = |index: u32| -> Result<Val<'cx>, Error> {
            Ok(if structured {
                b.add(b.mul(arg(index)?, stride), arg(index + 1)?)
            } else {
                arg(index)?
            })
        };
        let conv = self.conv;
        match opcode {
            // (59, handle, i32 row) -> %dx.types.CBufRet.T
            op::C_BUFFER_LOAD_LEGACY => {
                let ty = call.ty();
                let Some(d) = self.constant_buffer(&view)? else {
                    return Ok(Some(cx.null(ty)));
                };
                let row_ty = air.int_ty(4);
                let is_const_space = tcx.addrspace(d.pointer.ty()) == Some(2);
                let row = if crate::module::wave3_opt_enabled()
                    && is_const_space
                    && let Some(c_row) = const_i32_val(metadata::arg(call.raw(), 2))
                    && let Some(cur_bb) = b.insert_block()
                {
                    let key = (cur_bb.raw(), d.pointer.raw(), c_row);
                    if let Some(cached) = self.caches.lookup_dom(cur_bb.raw(), |bb| {
                        self.caches
                            .cbuffer_row_cache
                            .borrow()
                            .get(&(bb, d.pointer.raw(), c_row))
                            .copied()
                    }) {
                        cached
                    } else {
                        let loaded =
                            b.aligned_load(row_ty, b.gep(row_ty, d.pointer, &[arg(2)?]), 16);
                        b.mark_invariant_load(loaded);
                        self.caches
                            .cbuffer_row_cache
                            .borrow_mut()
                            .insert(key, loaded);
                        loaded
                    }
                } else {
                    let loaded = b.aligned_load(row_ty, b.gep(row_ty, d.pointer, &[arg(2)?]), 16);
                    if is_const_space {
                        b.mark_invariant_load(loaded);
                    }
                    loaded
                };
                let elem = tcx.field(ty, 0).ok_or_else(|| unsupported(call))?;
                let count = tcx.fields(ty).map_or(0, |f| f.len());
                let bits = primitive_bits(tcx, elem);
                let mut fields = Vec::with_capacity(count);
                for e in 0..u64::try_from(count).unwrap_or(0) {
                    let v = match bits {
                        32 => b.extract_element_u64(row, e),
                        16 => {
                            let word = b.extract_element_u64(row, e / 2);
                            let shift = self.int(if e % 2 == 0 { 0 } else { 16 });
                            b.trunc(b.lshr(word, shift), tcx.int(16))
                        }
                        // 64
                        _ => {
                            let i64_ty = tcx.int(64);
                            let lo = b.zext(b.extract_element_u64(row, e * 2), i64_ty);
                            let hi = b.zext(b.extract_element_u64(row, e * 2 + 1), i64_ty);
                            b.or(lo, b.shl(hi, cx.const_int(i64_ty, 32, false)))
                        }
                    };
                    fields.push(Some(b.bitcast(v, elem)));
                }
                Ok(Some(self.aggregate(ty, &fields)))
            }
            // (58, handle, i32 byteOffset, i32 alignment) -> T
            op::C_BUFFER_LOAD => {
                let ty = call.ty();
                let Some(d) = self.constant_buffer(&view)? else {
                    return Ok(Some(cx.null(ty)));
                };
                let align = arg(3)?
                    .const_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or_else(|| Error::new(b"dxil: non-constant cbufferLoad alignment"))?;
                if align != 0 && (!align.is_power_of_two() || align > (1 << 29)) {
                    return Err(Error::new(b"dxil: invalid cbufferLoad alignment"));
                }
                let space = tcx.addrspace(d.pointer.ty()).unwrap_or(0);
                let i8_ty = tcx.int(8);
                let bytes = b.pointer_cast(d.pointer, tcx.ptr(i8_ty, space));
                let offset64 = b.zext(arg(2)?, tcx.int(64));
                let offset_ptr = b.gep(i8_ty, bytes, &[offset64]);
                let ptr = b.pointer_cast(offset_ptr, tcx.ptr(ty, space));
                let load = b.aligned_load(ty, ptr, align.max(1));
                if space == 2 {
                    b.mark_invariant_load(load);
                }
                Ok(Some(load))
            }
            // (139, handle, i32 index, i32 elementOffset, i8 mask, i32 alignment)
            op::RAW_BUFFER_LOAD => {
                let mask = const_arg(call, 4, 0xf);
                let align = Some(const_arg(call, 5, 1));
                if let Some(shared) =
                    self.try_shared_struct_buffer_load(call, &view, mask, align)?
                {
                    return Ok(Some(shared));
                }
                if let Some(shared) = self.try_shared_raw_buffer_load(call, &view, mask, align)? {
                    return Ok(Some(shared));
                }
                let offset = byte_offset(2)?;
                self.buffer_load(call, &view, offset, mask, align)
            }
            // (140, handle, i32 index, i32 elementOffset, v0..v3, i8 mask, i32 alignment)
            op::RAW_BUFFER_STORE => {
                let offset = byte_offset(2)?;
                self.buffer_store(
                    call,
                    &view,
                    offset,
                    4,
                    const_arg(call, 8, 0xf),
                    Some(const_arg(call, 9, 1)),
                )
            }
            // (68, handle, i32 index, i32 offset)
            op::BUFFER_LOAD => {
                if kind == resource_kind::TYPED_BUFFER {
                    return self.typed_buffer_load(call, &view, arg(2)?);
                }
                let mask = extracted_components(call);
                if let Some(shared) = self.try_shared_struct_buffer_load(call, &view, mask, None)? {
                    return Ok(Some(shared));
                }
                if let Some(shared) = self.try_shared_raw_buffer_load(call, &view, mask, None)? {
                    return Ok(Some(shared));
                }
                let offset = byte_offset(2)?;
                self.buffer_load(call, &view, offset, mask, None)
            }
            // (69, handle, i32 index, i32 offset, v0..v3, i8 mask)
            op::BUFFER_STORE => {
                if kind == resource_kind::TYPED_BUFFER {
                    return self.typed_buffer_store(call, &view, arg(2)?);
                }
                let offset = byte_offset(2)?;
                self.buffer_store(call, &view, offset, 4, const_arg(call, 8, 0xf), None)
            }
            // (72, handle, i32 mipLevel)
            op::GET_DIMENSIONS => self.dimensions(call, &view),
            // (78, handle, i32 op, i32 c0, c1, c2, i32 value) -> old,
            // (79, handle, i32 c0, c1, c2, i32 compare, i32 value) -> old
            op::ATOMIC_BIN_OP | op::ATOMIC_COMPARE_EXCHANGE => {
                match tcx.kind(call.ty()) {
                    TyKind::Int(32) => {}
                    TyKind::Int(64) => return self.atomic64(opcode, call, &view),
                    _ => return Err(unsupported(call)),
                }
                if kind != resource_kind::RAW_BUFFER && !structured {
                    // Typed buffers and textures.
                    return self.texture_op(opcode, call, &view);
                }
                let cas = opcode == op::ATOMIC_COMPARE_EXCHANGE;
                let offset = byte_offset(if cas { 2 } else { 3 })?;
                let Some(buffer) = self.buffer(&view)? else {
                    return Ok(Some(self.int(0)));
                };
                // Null out of bounds, as loads and stores.
                let ptr = self.element_pointer(&buffer, offset, i32_ty);
                let old = if cas {
                    let relaxed = sys::ATOMIC_ORDERING_MONOTONIC;
                    let pair = b.atomic_cmpxchg(ptr, arg(5)?, arg(6)?, relaxed, relaxed, false);
                    b.extract_value(pair, 0)
                } else {
                    air.create_atomic_rmw(atomic_op(const_arg(call, 2, 0)), ptr, arg(6)?)?
                };
                Ok(Some(old))
            }
            op::TEXTURE_LOAD
            | op::TEXTURE_STORE
            | op::SAMPLE
            | op::SAMPLE_BIAS
            | op::SAMPLE_LEVEL
            | op::SAMPLE_GRAD
            | op::SAMPLE_CMP
            | op::SAMPLE_CMP_LEVEL_ZERO
            | op::TEXTURE_GATHER
            | op::TEXTURE_GATHER_CMP
            | op::CALCULATE_LOD
            | op::SAMPLE_CMP_GRAD
            | op::SAMPLE_CMP_BIAS => self.texture_op(opcode, call, &view),
            // (75, srv, i32 index) -> {f32, f32}: D3D's standard positions (`air_samplepos`)
            op::TEXTURE_2D_MS_GET_SAMPLE_POSITION => {
                // No texture: (0, 0), as the DXBC samplepos lowering.
                let count = match self.texture(&view)? {
                    Some(d) => {
                        let (tex, handle, _, _, _) = parts(d);
                        air.create_texture_query(
                            &tex,
                            handle,
                            Query::NumSamples,
                            Some(self.int(0)),
                        )?
                    }
                    None => self.int(0),
                };
                let pos = conv.sample_pos(count, arg(2)?)?;
                let value = self.aggregate(
                    call.ty(),
                    &[
                        Some(b.extract_element_u64(pos, 0)),
                        Some(b.extract_element_u64(pos, 1)),
                    ],
                );
                Ok(Some(value))
            }
            _ => Err(unsupported(call)),
        }
    }

    /// The buffer view of a handle (`Buffer`), `None` when unbound.
    fn buffer(&self, view: &Handle<'_, 'cx>) -> Result<Option<BufferDescriptor<'cx>>, Error> {
        let conv = self.conv;
        let query = || {
            if view.cls == resource_class::UAV {
                conv.binding
                    .uav_buffer(conv.air, conv.function, view.range, view.index)
            } else {
                conv.binding
                    .srv_buffer(conv.air, conv.function, view.range, view.index)
            }
        };
        if crate::module::wave3_opt_enabled()
            && let Some(cur_bb) = self.b().insert_block()
        {
            let key = (cur_bb.raw(), view.cls, view.range, view.index.raw());
            if let Some(cached) = self.caches.lookup_dom(cur_bb.raw(), |bb| {
                self.caches
                    .buffer_cache
                    .borrow()
                    .get(&(bb, view.cls, view.range, view.index.raw()))
                    .map(|opt| opt.as_ref().map(clone_buffer_descriptor))
            }) {
                return Ok(cached);
            }
            let desc = query()?;
            self.caches
                .buffer_cache
                .borrow_mut()
                .insert(key, desc.as_ref().map(clone_buffer_descriptor));
            return Ok(desc);
        }
        query()
    }

    /// The constant buffer view of a handle (`ConstantBuffer`), `None` when unbound.
    fn constant_buffer(
        &self,
        view: &Handle<'_, 'cx>,
    ) -> Result<Option<ConstantBufferDescriptor<'cx>>, Error> {
        let conv = self.conv;
        let query = || {
            conv.binding
                .constant_buffer(conv.air, conv.function, view.range, view.index)
        };
        if crate::module::wave3_opt_enabled()
            && let Some(cur_bb) = self.b().insert_block()
        {
            let key = (cur_bb.raw(), view.range, view.index.raw());
            if let Some(cached) = self.caches.lookup_dom(cur_bb.raw(), |bb| {
                self.caches
                    .cbuffer_cache
                    .borrow()
                    .get(&(bb, view.range, view.index.raw()))
                    .map(|opt| opt.as_ref().map(clone_cbuffer_descriptor))
            }) {
                return Ok(cached);
            }
            let desc = query()?;
            self.caches
                .cbuffer_cache
                .borrow_mut()
                .insert(key, desc.as_ref().map(clone_cbuffer_descriptor));
            return Ok(desc);
        }
        query()
    }

    /// The sampler view of a handle (`Sampler`), `None` when unbound.
    fn sampler_desc(
        &self,
        sampler_handle: &Handle<'_, 'cx>,
    ) -> Result<Option<SamplerDescriptor<'cx>>, Error> {
        let conv = self.conv;
        let query = || {
            conv.binding.sampler(
                conv.air,
                conv.function,
                sampler_handle.range,
                sampler_handle.index,
            )
        };
        if crate::module::wave3_opt_enabled()
            && let Some(cur_bb) = self.b().insert_block()
        {
            let key = (
                cur_bb.raw(),
                sampler_handle.range,
                sampler_handle.index.raw(),
            );
            if let Some(cached) = self.caches.lookup_dom(cur_bb.raw(), |bb| {
                self.caches
                    .sampler_cache
                    .borrow()
                    .get(&(bb, sampler_handle.range, sampler_handle.index.raw()))
                    .map(|opt| opt.as_ref().map(clone_sampler_descriptor))
            }) {
                return Ok(cached);
            }
            let desc = query()?;
            self.caches
                .sampler_cache
                .borrow_mut()
                .insert(key, desc.as_ref().map(clone_sampler_descriptor));
            return Ok(desc);
        }
        query()
    }

    /// The texture view of a handle (`Texture`), `None` when unbound.
    fn texture(&self, view: &Handle<'_, 'cx>) -> Result<Option<TextureDescriptor<'cx>>, Error> {
        let conv = self.conv;
        let query = || {
            if view.cls == resource_class::UAV {
                conv.binding
                    .uav_texture(conv.air, conv.function, view.range, view.index)
            } else {
                conv.binding
                    .srv_texture(conv.air, conv.function, view.range, view.index)
            }
        };
        if crate::module::wave3_opt_enabled()
            && let Some(cur_bb) = self.b().insert_block()
        {
            let key = (cur_bb.raw(), view.cls, view.range, view.index.raw());
            if let Some(cached) = self.caches.lookup_dom(cur_bb.raw(), |bb| {
                self.caches
                    .texture_cache
                    .borrow()
                    .get(&(bb, view.cls, view.range, view.index.raw()))
                    .map(|opt| opt.as_ref().map(clone_texture_descriptor))
            }) {
                return Ok(cached);
            }
            let desc = query()?;
            self.caches
                .texture_cache
                .borrow_mut()
                .insert(key, desc.as_ref().map(clone_texture_descriptor));
            return Ok(desc);
        }
        query()
    }

    /// A pointer to `count` consecutive `ty` at `byte_offset`, null unless all are in bounds.
    ///
    /// `AccessPointer` (E5); one `ty` is `ElementPointer`. Unchecked without metadata (a root
    /// descriptor) or with `DXMT_DXIL_BOUNDS=off`.
    fn access_pointer(
        &self,
        buffer: &BufferDescriptor<'cx>,
        byte_offset: Val<'cx>,
        ty: crate::llvm::Ty,
        count: u32,
    ) -> Val<'cx> {
        let b = self.b();
        let tcx = self.tcx();
        let space = tcx.addrspace(buffer.pointer.ty()).unwrap_or(0);
        let size = count.wrapping_mul(primitive_bits(tcx, ty) / 8);
        if crate::module::wave3_opt_enabled()
            && !bounds::off()
            && !bounds::per_component()
            && let Some(cur_bb) = b.insert_block()
        {
            let i8_ty = tcx.int(8);
            let i64_ty = tcx.int(64);
            if let Some((base_val, c_off)) = split_add_nuw_const(self.cx(), byte_offset)
                && let Some(end_size) = c_off.checked_add(size)
            {
                let base_ptr_i8 = self.cached_raw_base_ptr(cur_bb, buffer, base_val);
                let off_ptr = b.gep(
                    i8_ty,
                    base_ptr_i8,
                    &[self.cx().const_int(i64_ty, u64::from(c_off), false)],
                );
                let ptr = b.bitcast(off_ptr, tcx.ptr(ty, space));
                let Some(metadata) = buffer.metadata else {
                    return ptr;
                };
                if metadata.const_u64() == Some(0xffff_ffff) {
                    return ptr;
                }
                let in_bounds = self.in_bounds(metadata, base_val, end_size);
                return b.select(in_bounds, ptr, self.cx().null(ptr.ty()));
            }
            let base_ptr_i8 = self.cached_raw_base_ptr(cur_bb, buffer, byte_offset);
            let ptr = b.bitcast(base_ptr_i8, tcx.ptr(ty, space));
            let Some(metadata) = buffer.metadata else {
                return ptr;
            };
            if metadata.const_u64() == Some(0xffff_ffff) {
                return ptr;
            }
            let in_bounds = self.in_bounds(metadata, byte_offset, size);
            return b.select(in_bounds, ptr, self.cx().null(ptr.ty()));
        }
        let bytes = b.bitcast(buffer.pointer, tcx.ptr(tcx.int(8), space));
        let offset64 = b.zext(byte_offset, tcx.int(64));
        let ptr = b.bitcast(b.gep(tcx.int(8), bytes, &[offset64]), tcx.ptr(ty, space));
        let Some(metadata) = buffer.metadata else {
            return ptr;
        };
        if bounds::off()
            || (crate::module::wave3_opt_enabled() && metadata.const_u64() == Some(0xffff_ffff))
        {
            return ptr;
        }
        let in_bounds = self.in_bounds(metadata, byte_offset, size);
        b.select(in_bounds, ptr, self.cx().null(ptr.ty()))
    }

    /// `ElementPointer`: a bound-checked pointer to one `ty`, null out of bounds.
    fn element_pointer(
        &self,
        buffer: &BufferDescriptor<'cx>,
        byte_offset: Val<'cx>,
        ty: crate::llvm::Ty,
    ) -> Val<'cx> {
        self.access_pointer(buffer, byte_offset, ty, 1)
    }

    /// `bytes` from `byte_offset` lie inside the buffer's view, without wrapping (`InBounds`).
    ///
    /// An offset near 4 GiB (a -1 index, say) must not pass the check. In 32 bits (offset <=
    /// length - bytes, length >= bytes): Apple GPUs have no 64-bit integer ALU, and a 64-bit form
    /// cost SMITE 2 0.5 ms of vertex time per frame.
    fn in_bounds(&self, metadata: Val<'cx>, byte_offset: Val<'cx>, bytes: u32) -> Val<'cx> {
        if crate::module::wave3_opt_enabled()
            && let Some(cur_bb) = self.b().insert_block()
        {
            let key = (cur_bb.raw(), metadata.raw(), byte_offset.raw(), bytes);
            if let Some(cached) = self.caches.lookup_dom(cur_bb.raw(), |bb| {
                self.caches
                    .in_bounds_cache
                    .borrow()
                    .get(&(bb, metadata.raw(), byte_offset.raw(), bytes))
                    .copied()
            }) {
                return cached;
            }
            let b = self.b();
            let length = self.decode_low(metadata);
            let n = self.int(bytes);
            let fits = b.icmp(sys::INT_UGE, length, n);
            let inside = b.icmp(sys::INT_ULE, byte_offset, b.sub(length, n));
            let val = b.and(fits, inside);
            self.caches.in_bounds_cache.borrow_mut().insert(key, val);
            return val;
        }
        let b = self.b();
        let length = self.decode_low(metadata);
        let n = self.int(bytes);
        let fits = b.icmp(sys::INT_UGE, length, n);
        let inside = b.icmp(sys::INT_ULE, byte_offset, b.sub(length, n));
        b.and(fits, inside)
    }

    /// `LoadElement`: one bound-checked element, coherent where the view is.
    fn load_element(
        &self,
        buffer: &BufferDescriptor<'cx>,
        byte_offset: Val<'cx>,
        ty: crate::llvm::Ty,
        align: u32,
        invariant: bool,
    ) -> Result<Val<'cx>, Error> {
        let ptr = self.element_pointer(buffer, byte_offset, ty);
        if buffer.global_coherent {
            self.air().create_device_coherent_load(ty, ptr)
        } else {
            let load = self.b().aligned_load(ty, ptr, align);
            if invariant {
                self.b().mark_invariant_load_in_space(load, 1);
            }
            Ok(load)
        }
    }

    /// `StoreElement`: one bound-checked element, coherent where the view is.
    fn store_element(
        &self,
        buffer: &BufferDescriptor<'cx>,
        byte_offset: Val<'cx>,
        value: Val<'cx>,
        align: u32,
    ) -> Result<(), Error> {
        let ptr = self.element_pointer(buffer, byte_offset, value.ty());
        if buffer.global_coherent {
            self.air().create_device_coherent_store(value, ptr)?;
        } else {
            self.b().aligned_store(value, ptr, align);
        }
        Ok(())
    }

    /// Whether an SRV `addrspace(1)` buffer load is provably invariant across the shader.
    fn srv_buffer_load_is_invariant(
        &self,
        view: &Handle<'_, 'cx>,
        buffer: &BufferDescriptor<'cx>,
    ) -> bool {
        crate::module::wave3_opt_enabled()
            && view.cls == resource_class::SRV
            && !buffer.global_coherent
            && !self.dxil.writes_buffer_uav
            && buffer
                .metadata
                .is_some_and(|m| m.const_u64() == Some(0xffff_ffff) || !bounds::off())
    }

    /// `%dx.types.ResRet.T = {T, T, T, T, i32 status}`; components outside `mask` stay undef.
    ///
    /// `LowerBufferLoad`.
    fn buffer_load(
        &self,
        call: Val<'cx>,
        view: &Handle<'_, 'cx>,
        byte_offset: Val<'cx>,
        mask: u32,
        alignment: Option<u32>,
    ) -> Result<Option<Val<'cx>>, Error> {
        let Some(buffer) = self.buffer(view)? else {
            return Ok(Some(self.cx().null(call.ty())));
        };
        let tcx = self.tcx();
        let elem = tcx.field(call.ty(), 0).ok_or_else(|| unsupported(call))?;
        let size = primitive_bits(tcx, elem) / 8;
        let align = effective_struct_load_alignment(view, call, alignment, size);
        let invariant = self.srv_buffer_load_is_invariant(view, &buffer);
        Ok(Some(self.buffer_load_with_descriptor(
            call,
            &buffer,
            byte_offset,
            mask,
            Some(align),
            invariant,
        )?))
    }

    /// Lowers a raw or structured buffer load against an already-resolved `buffer` descriptor.
    fn buffer_load_with_descriptor(
        &self,
        call: Val<'cx>,
        buffer: &BufferDescriptor<'cx>,
        byte_offset: Val<'cx>,
        mask: u32,
        alignment: Option<u32>,
        invariant: bool,
    ) -> Result<Val<'cx>, Error> {
        let b = self.b();
        let tcx = self.tcx();
        let ty = call.ty();
        let elem = tcx.field(ty, 0).ok_or_else(|| unsupported(call))?;
        let mut fields = [None; 5];
        let size = primitive_bits(tcx, elem) / 8;
        let raw_align = alignment.unwrap_or(size);
        let align = sanitize_buffer_alignment(raw_align);
        let scalar_align = align.clamp(1, size.max(1));
        if bounds::per_component() {
            for (c, field) in (0..4_u32).zip(&mut fields) {
                if mask & (1 << c) != 0 {
                    let offset = b.add(byte_offset, self.int(c.wrapping_mul(size)));
                    *field =
                        Some(self.load_element(buffer, offset, elem, scalar_align, invariant)?);
                }
            }
            fields[4] = Some(self.int(1));
            return Ok(self.aggregate(ty, &fields));
        }
        // One check for every component loaded: all of them or none (E5).
        let count = if mask == 0 {
            0
        } else {
            32 - mask.leading_zeros()
        };
        let base = self.access_pointer(buffer, byte_offset, elem, count);
        self.load_from_base(
            ty,
            elem,
            base,
            mask,
            align,
            &BufferLoadMode {
                global_coherent: buffer.global_coherent,
                invariant,
            },
        )
    }

    /// Whether a cached same-element `StructuredBuffer` load may be marked `!invariant.load`.
    const fn struct_elem_is_invariant(&self, view: &Handle<'_, 'cx>) -> bool {
        view.cls == resource_class::SRV
            && !view
                .resource
                .flags
                .contains(ResourceFlags::GLOBALLY_COHERENT)
            && !self.dxil.writes_buffer_uav
    }

    /// Unpacks a `ResRet` aggregate from a coalesced `<4 x i32>` or `<2 x i32>` vector load.
    fn extract_struct_vec_resret(
        &self,
        vec_val: Val<'cx>,
        ty: crate::llvm::Ty,
        elem: crate::llvm::Ty,
        lane_base: u32,
        mask: u32,
    ) -> Val<'cx> {
        let b = self.b();
        let i32_ty = self.tcx().int(32);
        let mut fields = [None; 5];
        for (c, field) in (0..4_u32).zip(&mut fields) {
            if mask & (1 << c) != 0 {
                let word = b.extract_element_u64(vec_val, u64::from(lane_base + c));
                *field = Some(if elem == i32_ty {
                    word
                } else {
                    b.bitcast(word, elem)
                });
            }
        }
        fields[4] = Some(self.int(1));
        self.aggregate(ty, &fields)
    }

    /// Attempts branchless 16-byte (`<4 x i32>`) or 8-byte (`<2 x i32>`) same-block coalescing.
    fn try_coalesce_struct_window(
        &self,
        elem_ptr_i8: Val<'cx>,
        spec: &StructElemLoad<'cx>,
        stride: u32,
        invariant: bool,
        peers: &[StructPeer<'cx>],
    ) -> Option<Val<'cx>> {
        let tcx = self.tcx();
        if primitive_bits(tcx, spec.elem) != 32 || !spec.c_eoff.is_multiple_of(4) {
            return None;
        }
        let first_count = 32 - spec.mask.leading_zeros();
        let try_window = |lanes: u32, md_name: &[u8]| -> Option<Val<'cx>> {
            let align = lanes * 4;
            if !stride.is_multiple_of(align) {
                return None;
            }
            let w_off = spec.c_eoff & !(align - 1);
            let w_end = w_off.checked_add(align)?;
            if w_end > stride {
                return None;
            }
            if spec.c_eoff < w_off
                || spec
                    .c_eoff
                    .checked_add(first_count * 4)
                    .is_none_or(|end| end > w_end)
            {
                return None;
            }
            let mut covered_dwords = covered_dword_bits(spec.c_eoff - w_off, spec.mask);
            let mut has_count_ge_2 = first_count >= 2;
            let mut window_peers = Vec::new();
            for peer in peers {
                if !peer.value_safe {
                    continue;
                }
                if primitive_bits(tcx, peer.elem) != 32 || !peer.c_eoff.is_multiple_of(4) {
                    continue;
                }
                let p_count = 32 - peer.mask.leading_zeros();
                if peer.c_eoff >= w_off
                    && peer
                        .c_eoff
                        .checked_add(p_count * 4)
                        .is_some_and(|end| end <= w_end)
                {
                    covered_dwords |= covered_dword_bits(peer.c_eoff - w_off, peer.mask);
                    has_count_ge_2 |= p_count >= 2;
                    window_peers.push(peer.call);
                }
            }
            if window_peers.is_empty() {
                return None;
            }
            let qualifies = if lanes == 4 {
                covered_dwords.count_ones() >= 3 || has_count_ge_2
            } else {
                covered_dwords == 0b11
            };
            if !qualifies {
                return None;
            }

            let cx = self.cx();
            let b = self.b();
            let space = tcx.addrspace(elem_ptr_i8.ty()).unwrap_or(DEVICE);
            let ptr_i8 = if w_off == 0 {
                elem_ptr_i8
            } else {
                let off64 = cx.const_int(tcx.int(64), u64::from(w_off), false);
                b.gep(tcx.int(8), elem_ptr_i8, &[off64])
            };
            let vec_ty = tcx.vector(tcx.int(32), lanes);
            let vptr = b.bitcast(ptr_i8, tcx.ptr(vec_ty, space));
            let vec_val = b.aligned_load(vec_ty, vptr, align);
            if invariant {
                b.mark_invariant_load_in_space(vec_val, 1);
            }
            let kind_vec = md_kind(cx, md_name);
            for peer_call in window_peers {
                attach_value_md(cx, peer_call.raw(), kind_vec, vec_val);
            }
            let lane_base = (spec.c_eoff - w_off) / 4;
            Some(self.extract_struct_vec_resret(vec_val, spec.ty, spec.elem, lane_base, spec.mask))
        };

        try_window(4, MD_STRUCT_VEC4).or_else(|| try_window(2, MD_STRUCT_VEC2))
    }

    /// Shares a single bounds check across multiple loads of the same `StructuredBuffer` element.
    fn try_shared_struct_buffer_load(
        &self,
        call: Val<'cx>,
        view: &Handle<'_, 'cx>,
        mask: u32,
        alignment: Option<u32>,
    ) -> Result<Option<Val<'cx>>, Error> {
        if !crate::module::wave3_opt_enabled() || bounds::off() || bounds::per_component() {
            return Ok(None);
        }
        let cx = self.cx();
        let b = self.b();
        let tcx = self.tcx();
        let ty = call.ty();
        let elem = tcx.field(ty, 0).ok_or_else(|| unsupported(call))?;
        let size = primitive_bits(tcx, elem) / 8;
        if size == 0 {
            return Ok(None);
        }
        let align = effective_struct_load_alignment(view, call, alignment, size);

        // Reuse an already coalesced `<4 x i32>` or `<2 x i32>` load in this basic block first.
        if let Some(vec_val) = take_value_md(cx, call.raw(), MD_STRUCT_VEC4)? {
            let _ = take_value_md(cx, call.raw(), MD_STRUCT_ELEM)?;
            let c_eoff = const_i32_val(metadata::arg(call.raw(), 3)).unwrap_or(0);
            let lane_base = (c_eoff & 15) / 4;
            return Ok(Some(
                self.extract_struct_vec_resret(vec_val, ty, elem, lane_base, mask),
            ));
        }
        if let Some(vec_val) = take_value_md(cx, call.raw(), MD_STRUCT_VEC2)? {
            let _ = take_value_md(cx, call.raw(), MD_STRUCT_ELEM)?;
            let c_eoff = const_i32_val(metadata::arg(call.raw(), 3)).unwrap_or(0);
            let lane_base = (c_eoff & 7) / 4;
            return Ok(Some(
                self.extract_struct_vec_resret(vec_val, ty, elem, lane_base, mask),
            ));
        }

        // Reuse an already bounds-checked same-element StructuredBuffer base pointer if present.
        if let Some(elem_ptr_i8) = take_value_md(cx, call.raw(), MD_STRUCT_ELEM)? {
            let invariant = self.struct_elem_is_invariant(view);
            let c_eoff = const_i32_val(metadata::arg(call.raw(), 3));
            if view.resource.kind == resource_kind::STRUCTURED_BUFFER
                && let Some(c_eoff) = c_eoff
            {
                let stride = view.resource.stride;
                let count = if mask == 0 {
                    0
                } else {
                    32 - mask.leading_zeros()
                };
                if (8..=4096).contains(&stride)
                    && !view
                        .resource
                        .flags
                        .contains(ResourceFlags::GLOBALLY_COHERENT)
                    && mask != 0
                    && primitive_bits(tcx, elem) == 32
                    && c_eoff.is_multiple_of(4)
                    && count
                        .checked_mul(size)
                        .and_then(|bytes| c_eoff.checked_add(bytes))
                        .is_some_and(|end| end <= stride)
                {
                    let raw_index_arg = self.arg(call, 2)?;
                    let peers =
                        self.scan_same_element_peers(call, view, raw_index_arg, stride, true);
                    let spec = StructElemLoad {
                        ty,
                        elem,
                        mask,
                        align,
                        raw_index_arg,
                        c_eoff,
                    };
                    if let Some(coalesced) = self.try_coalesce_struct_window(
                        elem_ptr_i8,
                        &spec,
                        stride,
                        invariant,
                        &peers,
                    ) {
                        return Ok(Some(coalesced));
                    }
                }
            }
            return Ok(Some(self.load_from_struct_elem_ptr(
                elem_ptr_i8,
                ty,
                elem,
                c_eoff.unwrap_or(0),
                mask,
                align,
                invariant,
            )?));
        }

        if view.resource.kind != resource_kind::STRUCTURED_BUFFER {
            return Ok(None);
        }
        let stride = view.resource.stride;
        if !(8..=4096).contains(&stride)
            || view
                .resource
                .flags
                .contains(ResourceFlags::GLOBALLY_COHERENT)
            || mask == 0
        {
            return Ok(None);
        }
        let Some(c_eoff) = const_i32_val(metadata::arg(call.raw(), 3)) else {
            return Ok(None);
        };
        let count = 32 - mask.leading_zeros();
        let Some(access_bytes) = count.checked_mul(size) else {
            return Ok(None);
        };
        if c_eoff
            .checked_add(access_bytes)
            .is_some_and(|end| end <= stride)
        {
            let raw_index_arg = self.arg(call, 2)?;
            if let Some(cur_bb) = b.insert_block()
                && let Some(elem_ptr_i8) = self.caches.lookup_dom(cur_bb.raw(), |bb| {
                    self.caches
                        .struct_elem_ptrs
                        .borrow()
                        .get(&(
                            bb,
                            view.cls,
                            view.range,
                            view.index.raw(),
                            raw_index_arg.raw(),
                            stride,
                        ))
                        .copied()
                })
            {
                let invariant = self.struct_elem_is_invariant(view);
                let spec = StructElemLoad {
                    ty,
                    elem,
                    mask,
                    align,
                    raw_index_arg,
                    c_eoff,
                };
                if primitive_bits(tcx, elem) == 32 && c_eoff.is_multiple_of(4) {
                    let peers =
                        self.scan_same_element_peers(call, view, raw_index_arg, stride, true);
                    if let Some(coalesced) = self.try_coalesce_struct_window(
                        elem_ptr_i8,
                        &spec,
                        stride,
                        invariant,
                        &peers,
                    ) {
                        return Ok(Some(coalesced));
                    }
                }
                return Ok(Some(self.load_from_struct_elem_ptr(
                    elem_ptr_i8,
                    ty,
                    elem,
                    c_eoff,
                    mask,
                    align,
                    invariant,
                )?));
            }
            let peers = self.scan_same_element_peers(call, view, raw_index_arg, stride, false);
            let has_cross_block_peer = peers.is_empty()
                && self.has_other_func_struct_peer(call, view, raw_index_arg, stride);
            if !peers.is_empty() || has_cross_block_peer {
                return self.emit_struct_elem_shared(
                    call,
                    view,
                    &StructElemLoad {
                        ty,
                        elem,
                        mask,
                        align,
                        raw_index_arg,
                        c_eoff,
                    },
                    stride,
                    &peers,
                );
            }
        }

        Ok(None)
    }

    /// Computes or reuses `%raw_base = (i8 addrspace(1)*)buffer.pointer + base_val` in `cur_bb`.
    fn cached_raw_base_ptr(
        &self,
        cur_bb: crate::llvm::Block<'cx>,
        buffer: &BufferDescriptor<'cx>,
        base_val: Val<'cx>,
    ) -> Val<'cx> {
        let b = self.b();
        let tcx = self.tcx();
        let i8_ty = tcx.int(8);
        let i64_ty = tcx.int(64);
        let space = tcx.addrspace(buffer.pointer.ty()).unwrap_or(0);
        let key = (cur_bb.raw(), buffer.pointer.raw(), base_val.raw());
        if let Some(cached) = self.caches.lookup_dom(cur_bb.raw(), |bb| {
            self.caches
                .raw_base_ptrs
                .borrow()
                .get(&(bb, buffer.pointer.raw(), base_val.raw()))
                .copied()
        }) {
            return cached;
        }
        let bytes = b.bitcast(buffer.pointer, tcx.ptr(i8_ty, space));
        let off64 = b.zext(base_val, i64_ty);
        let base_ptr_i8 = b.gep(i8_ty, bytes, &[off64]);
        self.caches
            .raw_base_ptrs
            .borrow_mut()
            .insert(key, base_ptr_i8);
        base_ptr_i8
    }

    /// Shares one `in_bounds` check across same-block `RAW_BUFFER` loads sharing `base_val`.
    fn try_shared_raw_buffer_load(
        &self,
        call: Val<'cx>,
        view: &Handle<'_, 'cx>,
        mask: u32,
        alignment: Option<u32>,
    ) -> Result<Option<Val<'cx>>, Error> {
        if !crate::module::wave3_opt_enabled()
            || bounds::off()
            || bounds::per_component()
            || view.resource.kind != resource_kind::RAW_BUFFER
            || mask == 0
        {
            return Ok(None);
        }
        let cx = self.cx();
        let b = self.b();
        let tcx = self.tcx();
        let Some(cur_bb) = b.insert_block() else {
            return Ok(None);
        };
        let ty = call.ty();
        let elem = tcx.field(ty, 0).ok_or_else(|| unsupported(call))?;
        let size = primitive_bits(tcx, elem) / 8;
        if size == 0 {
            return Ok(None);
        }
        let align = effective_struct_load_alignment(view, call, alignment, size);
        let count = 32 - mask.leading_zeros();
        let Some(access_bytes) = count.checked_mul(size) else {
            return Ok(None);
        };
        let raw_off = self.arg(call, 2)?;
        let (base_val, c_off) = split_add_nuw_const(cx, raw_off).unwrap_or((raw_off, 0));
        let Some(self_end) = c_off.checked_add(access_bytes) else {
            return Ok(None);
        };
        if self_end > 4096 {
            return Ok(None);
        }

        let Some(buffer) = self.buffer(view)? else {
            return Ok(Some(cx.null(ty)));
        };
        let invariant = self.srv_buffer_load_is_invariant(view, &buffer);

        let load_with_ok = |shared_ok: Val<'cx>| -> Result<Val<'cx>, Error> {
            let space = tcx.addrspace(buffer.pointer.ty()).unwrap_or(DEVICE);
            let i8_ty = tcx.int(8);
            let i64_ty = tcx.int(64);
            let base_ptr_i8 = self.cached_raw_base_ptr(cur_bb, &buffer, base_val);
            let off_ptr = if c_off == 0 {
                base_ptr_i8
            } else {
                b.gep(
                    i8_ty,
                    base_ptr_i8,
                    &[cx.const_int(i64_ty, u64::from(c_off), false)],
                )
            };
            let typed_ptr = b.bitcast(off_ptr, tcx.ptr(elem, space));
            let checked_ptr = b.select(shared_ok, typed_ptr, cx.null(typed_ptr.ty()));
            self.load_from_base(
                ty,
                elem,
                checked_ptr,
                mask,
                align,
                &BufferLoadMode {
                    global_coherent: buffer.global_coherent,
                    invariant,
                },
            )
        };

        if let Some(shared_ok) = take_value_md(cx, call.raw(), MD_RAW_OK)? {
            return Ok(Some(load_with_ok(shared_ok)?));
        }

        let Some(metadata) = buffer.metadata else {
            return Ok(None);
        };
        if metadata.const_u64() == Some(0xffff_ffff) {
            return Ok(None);
        }

        let mut max_end = self_end;
        let mut peers = Vec::new();
        let kind_raw_ok = md_kind(cx, MD_RAW_OK);
        // SAFETY: `call` is a live instruction in a basic block.
        let mut cur = unsafe { sys::get_next_instruction(call.raw()) };
        while !cur.is_null() {
            // SAFETY: `cur` is a live instruction of the basic block.
            let next = unsafe { sys::get_next_instruction(cur) };
            // SAFETY: `cur` is a live instruction of the basic block.
            let is_call = !unsafe { sys::is_a_call_inst(cur) }.is_null();
            if is_call {
                let op = op_code(cur);
                if is_barrier_op(op) || (view.cls == resource_class::UAV && is_uav_write_op(op)) {
                    break;
                }
                if (op == op::RAW_BUFFER_LOAD || op == op::BUFFER_LOAD)
                    && !has_md(cur, kind_raw_ok)
                    && let Ok(other_call) = super::lower::lift(cx, cur)
                    && let Ok(other_view) = self.handle(other_call, 1)
                    && other_view.cls == view.cls
                    && other_view.range == view.range
                    && other_view.index.raw() == view.index.raw()
                    && other_view.resource.kind == resource_kind::RAW_BUFFER
                {
                    let peer_off = self.arg(other_call, 2)?;
                    let (peer_base, peer_c_off) =
                        split_add_nuw_const(cx, peer_off).unwrap_or((peer_off, 0));
                    if peer_base.raw() == base_val.raw() {
                        let peer_mask = if op == op::RAW_BUFFER_LOAD {
                            const_arg(other_call, 4, 0xf)
                        } else {
                            extracted_components(other_call)
                        };
                        if peer_mask != 0
                            && let Some(peer_elem) = tcx.field(other_call.ty(), 0)
                        {
                            let peer_size = primitive_bits(tcx, peer_elem) / 8;
                            let peer_count = 32 - peer_mask.leading_zeros();
                            if peer_size > 0
                                && let Some(peer_bytes) = peer_count.checked_mul(peer_size)
                                && let Some(peer_end) = peer_c_off.checked_add(peer_bytes)
                                && peer_end <= 4096
                            {
                                max_end = max_end.max(peer_end);
                                peers.push(other_call.raw());
                            }
                        }
                    }
                }
            } else if view.cls == resource_class::UAV && is_addrspace1_write_inst(cur) {
                break;
            }
            cur = next;
        }
        if peers.is_empty() {
            return Ok(None);
        }
        let shared_ok = self.in_bounds(metadata, base_val, max_end);
        for peer_raw in peers {
            attach_value_md(cx, peer_raw, kind_raw_ok, shared_ok);
        }
        Ok(Some(load_with_ok(shared_ok)?))
    }

    /// Loads `mask` elements at byte offset `c_eoff` off a checked `elem_ptr_i8`.
    #[expect(clippy::too_many_arguments, reason = "internal element load helper")]
    fn load_from_struct_elem_ptr(
        &self,
        elem_ptr_i8: Val<'cx>,
        ty: crate::llvm::Ty,
        elem: crate::llvm::Ty,
        c_eoff: u32,
        mask: u32,
        align: u32,
        invariant: bool,
    ) -> Result<Val<'cx>, Error> {
        let b = self.b();
        let cx = self.cx();
        let tcx = self.tcx();
        let space = tcx.addrspace(elem_ptr_i8.ty()).unwrap_or(DEVICE);
        let ptr_i8 = if c_eoff == 0 {
            elem_ptr_i8
        } else {
            let off64 = cx.const_int(tcx.int(64), u64::from(c_eoff), false);
            b.gep(tcx.int(8), elem_ptr_i8, &[off64])
        };
        let base = b.bitcast(ptr_i8, tcx.ptr(elem, space));
        self.load_from_base(
            ty,
            elem,
            base,
            mask,
            align,
            &BufferLoadMode {
                global_coherent: false,
                invariant,
            },
        )
    }

    /// Returns whether another `StructuredBuffer` load in the same function shares `index_val`.
    fn has_other_func_struct_peer(
        &self,
        first_call: Val<'cx>,
        view: &Handle<'_, 'cx>,
        index_val: Val<'cx>,
        stride: u32,
    ) -> bool {
        let cx = self.cx();
        let tcx = self.tcx();
        let fn_raw = self.conv.function.val().raw();
        // SAFETY: `index_val` is a live value of the module.
        let mut next_use = unsafe { sys::get_first_use(index_val.raw()) };
        while !next_use.is_null() {
            // SAFETY: `next_use` is a live use entry.
            let user = unsafe { sys::get_user(next_use) };
            // SAFETY: `next_use` is a live use entry.
            next_use = unsafe { sys::get_next_use(next_use) };
            if user == first_call.raw() || user.is_null() {
                continue;
            }
            // SAFETY: `user` is a live value.
            if unsafe { sys::is_a_call_inst(user) }.is_null() {
                continue;
            }
            // SAFETY: `user` is a live `CallInst`.
            let bb = unsafe { sys::get_instruction_parent(user) };
            let parent_fn = if bb.is_null() {
                core::ptr::null_mut()
            } else {
                // SAFETY: `bb` is a live basic block.
                unsafe { sys::get_basic_block_parent(bb) }
            };
            if parent_fn != fn_raw {
                continue;
            }
            let op = op_code(user);
            if (op == op::RAW_BUFFER_LOAD || op == op::BUFFER_LOAD)
                && metadata::arg(user, 2) == index_val.raw()
                && let Ok(other_call) = super::lower::lift(cx, user)
                && let Ok(other_view) = self.handle(other_call, 1)
                && other_view.cls == view.cls
                && other_view.range == view.range
                && other_view.index.raw() == view.index.raw()
                && other_view.resource.kind == resource_kind::STRUCTURED_BUFFER
                && other_view.resource.stride == stride
                && let Some(eoff) = const_i32_val(metadata::arg(user, 3))
            {
                let mask = if op == op::RAW_BUFFER_LOAD {
                    const_arg(other_call, 4, 0xf)
                } else {
                    extracted_components(other_call)
                };
                if mask != 0
                    && let Some(elem) = tcx.field(other_call.ty(), 0)
                {
                    let size = primitive_bits(tcx, elem) / 8;
                    let count = 32 - mask.leading_zeros();
                    if size > 0
                        && let Some(bytes) = count.checked_mul(size)
                        && eoff.checked_add(bytes).is_some_and(|end| end <= stride)
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    /// Scans forward in `first_call`'s block for matching same-element `StructuredBuffer` loads.
    ///
    /// When `stop_at_hazard` is true, stops at the first barrier or UAV-write hazard (used for
    /// same-block vector coalescing); otherwise continues scanning past hazards with
    /// `value_safe = false` so later peers can still share `elem_ptr_i8`.
    fn scan_same_element_peers(
        &self,
        first_call: Val<'cx>,
        view: &Handle<'_, 'cx>,
        index_val: Val<'cx>,
        stride: u32,
        stop_at_hazard: bool,
    ) -> Vec<StructPeer<'cx>> {
        let mut peers = Vec::new();
        let cx = self.cx();
        let tcx = self.tcx();
        let kind_struct = md_kind(cx, MD_STRUCT_ELEM);
        let kind_vec4 = md_kind(cx, MD_STRUCT_VEC4);
        let kind_vec2 = md_kind(cx, MD_STRUCT_VEC2);
        let mut hazard_hit = false;
        // SAFETY: `first_call` is a live instruction in a basic block.
        let mut cur = unsafe { sys::get_next_instruction(first_call.raw()) };
        while !cur.is_null() {
            // SAFETY: `cur` is a live instruction of the basic block.
            let next = unsafe { sys::get_next_instruction(cur) };
            // SAFETY: `cur` is a live instruction of the basic block.
            let is_call = !unsafe { sys::is_a_call_inst(cur) }.is_null();
            if is_call {
                let op = op_code(cur);
                if is_barrier_op(op) || (view.cls == resource_class::UAV && is_uav_write_op(op)) {
                    hazard_hit = true;
                    if stop_at_hazard {
                        break;
                    }
                    cur = next;
                    continue;
                }
                if (op == op::RAW_BUFFER_LOAD || op == op::BUFFER_LOAD)
                    && !has_md(cur, kind_vec4)
                    && !has_md(cur, kind_vec2)
                    && (stop_at_hazard || !has_md(cur, kind_struct))
                    && let Ok(other_call) = super::lower::lift(cx, cur)
                    && let Ok(other_view) = self.handle(other_call, 1)
                    && other_view.cls == view.cls
                    && other_view.range == view.range
                    && other_view.index.raw() == view.index.raw()
                    && other_view.resource.kind == resource_kind::STRUCTURED_BUFFER
                    && other_view.resource.stride == stride
                    && metadata::arg(cur, 2) == index_val.raw()
                    && let Some(eoff) = const_i32_val(metadata::arg(cur, 3))
                {
                    let mask = if op == op::RAW_BUFFER_LOAD {
                        const_arg(other_call, 4, 0xf)
                    } else {
                        extracted_components(other_call)
                    };
                    if mask != 0
                        && let Some(elem) = tcx.field(other_call.ty(), 0)
                    {
                        let size = primitive_bits(tcx, elem) / 8;
                        let count = 32 - mask.leading_zeros();
                        if size > 0
                            && let Some(bytes) = count.checked_mul(size)
                            && eoff.checked_add(bytes).is_some_and(|end| end <= stride)
                        {
                            peers.push(StructPeer {
                                call: other_call,
                                value_safe: !hazard_hit,
                                elem,
                                c_eoff: eoff,
                                mask,
                            });
                        }
                    }
                }
            } else if view.cls == resource_class::UAV && is_addrspace1_write_inst(cur) {
                hazard_hit = true;
                if stop_at_hazard {
                    break;
                }
            }
            cur = next;
        }
        peers
    }

    /// Emits a single bounds-checked `elem_ptr_i8` for `first_call` and tags `peers`.
    fn emit_struct_elem_shared(
        &self,
        first_call: Val<'cx>,
        view: &Handle<'_, 'cx>,
        spec: &StructElemLoad<'cx>,
        stride: u32,
        peers: &[StructPeer<'cx>],
    ) -> Result<Option<Val<'cx>>, Error> {
        let Some(buffer) = self.buffer(view)? else {
            return Ok(Some(self.cx().null(spec.ty)));
        };
        let b = self.b();
        let tcx = self.tcx();
        let cx = self.cx();
        let invariant = self.srv_buffer_load_is_invariant(view, &buffer);
        let elem_base = b.mul(spec.raw_index_arg, self.int(stride));
        if buffer.global_coherent || buffer.metadata.is_none() {
            let offset = if spec.c_eoff == 0 {
                elem_base
            } else {
                b.add(elem_base, self.int(spec.c_eoff))
            };
            return Ok(Some(self.buffer_load_with_descriptor(
                first_call,
                &buffer,
                offset,
                spec.mask,
                Some(spec.align),
                invariant,
            )?));
        }

        let i8_ty = tcx.int(8);
        let elem_ptr_i8 = self.access_pointer(&buffer, elem_base, i8_ty, stride);
        if let Some(cur_bb) = b.insert_block() {
            self.caches.struct_elem_ptrs.borrow_mut().insert(
                (
                    cur_bb.raw(),
                    view.cls,
                    view.range,
                    view.index.raw(),
                    spec.raw_index_arg.raw(),
                    stride,
                ),
                elem_ptr_i8,
            );
        }
        let kind_struct = md_kind(cx, MD_STRUCT_ELEM);
        for peer in peers {
            attach_value_md(cx, peer.call.raw(), kind_struct, elem_ptr_i8);
        }
        if let Some(coalesced) =
            self.try_coalesce_struct_window(elem_ptr_i8, spec, stride, invariant, peers)
        {
            return Ok(Some(coalesced));
        }
        Ok(Some(self.load_from_struct_elem_ptr(
            elem_ptr_i8,
            spec.ty,
            spec.elem,
            spec.c_eoff,
            spec.mask,
            spec.align,
            invariant,
        )?))
    }

    /// Loads `mask` components from an already bounds-checked base pointer `base`.
    fn load_from_base(
        &self,
        ty: crate::llvm::Ty,
        elem: crate::llvm::Ty,
        base: Val<'cx>,
        mask: u32,
        align: u32,
        mode: &BufferLoadMode,
    ) -> Result<Val<'cx>, Error> {
        let b = self.b();
        let tcx = self.tcx();
        let mut fields = [None; 5];
        let elem_bits = primitive_bits(tcx, elem);
        let size = elem_bits / 8;
        let scalar_align = align.clamp(1, size.max(1));
        if crate::module::wave3_opt_enabled()
            && !mode.global_coherent
            && let Some(vec_count) = raw_vector_lanes(mask, size, align, elem_bits)
        {
            let vec_ty = tcx.vector(elem, vec_count);
            let space = tcx.addrspace(base.ty()).unwrap_or(0);
            let vptr = b.bitcast(base, tcx.ptr(vec_ty, space));
            let load_align = if vec_count == 3 {
                scalar_align
            } else {
                align.max(1)
            };
            let vec_val = b.aligned_load(vec_ty, vptr, load_align);
            if mode.invariant {
                b.mark_invariant_load_in_space(vec_val, 1);
            }
            for (c, field) in (0..vec_count).zip(&mut fields) {
                *field = Some(b.extract_element_u64(vec_val, u64::from(c)));
            }
        } else {
            for (c, field) in (0..4_u32).zip(&mut fields) {
                if mask & (1 << c) != 0 {
                    let ptr = b.const_gep1_32(elem, base, c);
                    *field = Some(if mode.global_coherent {
                        self.air().create_device_coherent_load(elem, ptr)?
                    } else {
                        let load = b.aligned_load(elem, ptr, scalar_align);
                        if mode.invariant {
                            b.mark_invariant_load_in_space(load, 1);
                        }
                        load
                    });
                }
            }
        }
        // Status: fully mapped.
        fields[4] = Some(self.int(1));
        Ok(self.aggregate(ty, &fields))
    }

    /// The `mask` values from argument `first_value` stored, each bound-checked.
    ///
    /// `LowerBufferStore`.
    fn buffer_store(
        &self,
        call: Val<'cx>,
        view: &Handle<'_, 'cx>,
        byte_offset: Val<'cx>,
        first_value: u32,
        mask: u32,
        alignment: Option<u32>,
    ) -> Result<Option<Val<'cx>>, Error> {
        let Some(buffer) = self.buffer(view)? else {
            return Ok(None);
        };
        if mask == 0 {
            return Ok(None);
        }
        let b = self.b();
        let tcx = self.tcx();
        let elem = self.arg(call, first_value)?.ty();
        let size = primitive_bits(tcx, elem) / 8;
        let align = effective_struct_load_alignment(view, call, alignment, size);
        let scalar_align = align.clamp(1, size.max(1));
        if bounds::per_component() || !crate::module::wave3_opt_enabled() {
            for c in 0..4_u32 {
                if mask & (1 << c) != 0 {
                    let offset = b.add(byte_offset, self.int(c.wrapping_mul(size)));
                    self.store_element(
                        &buffer,
                        offset,
                        self.arg(call, first_value + c)?,
                        scalar_align,
                    )?;
                }
            }
        } else {
            let count = 32 - mask.leading_zeros();
            let base = self.access_pointer(&buffer, byte_offset, elem, count);
            let elem_bits = primitive_bits(tcx, elem);
            if !buffer.global_coherent
                && let Some(vec_count) = raw_vector_lanes(mask, size, align, elem_bits)
            {
                let vec_ty = tcx.vector(elem, vec_count);
                let space = tcx.addrspace(base.ty()).unwrap_or(0);
                let vptr = b.bitcast(base, tcx.ptr(vec_ty, space));
                let mut vec_val = self.cx().undef(vec_ty);
                for c in 0..vec_count {
                    vec_val =
                        b.insert_element_u64(vec_val, self.arg(call, first_value + c)?, c.into());
                }
                let store_align = if vec_count == 3 {
                    scalar_align
                } else {
                    align.max(1)
                };
                b.aligned_store(vec_val, vptr, store_align);
            } else {
                for c in 0..4_u32 {
                    if mask & (1 << c) != 0 {
                        let ptr = b.const_gep1_32(elem, base, c);
                        let value = self.arg(call, first_value + c)?;
                        if buffer.global_coherent {
                            self.air().create_device_coherent_store(value, ptr)?;
                        } else {
                            b.aligned_store(value, ptr, scalar_align);
                        }
                    }
                }
            }
        }
        Ok(None)
    }

    /// A typed buffer read (`LowerTypedBufferLoad`).
    ///
    /// Typed buffers are Metal texture buffers; the descriptor's metadata holds the view's first
    /// element and element count (as the DXBC `ld`/`store_uav_typed` lowering reads it).
    fn typed_buffer_load(
        &self,
        call: Val<'cx>,
        view: &Handle<'_, 'cx>,
        index: Val<'cx>,
    ) -> Result<Option<Val<'cx>>, Error> {
        let b = self.b();
        let air = self.air();
        let cx = self.cx();
        let ty = call.ty();
        let Some(d) = self.texture(view)? else {
            return Ok(Some(cx.null(ty)));
        };
        let (tex, handle, metadata, coherent, _) = parts(d);
        let address = if crate::module::wave3_opt_enabled()
            && !bounds::off()
            && !bounds::per_component()
            && view.cls == resource_class::SRV
        {
            if let Some(coord0) = take_value_md(cx, call.raw(), MD_TYPED_COORD0)? {
                let k = split_add_nuw_const(cx, index).map_or(0, |(_, c)| c);
                if k == 0 {
                    coord0
                } else {
                    b.add(coord0, self.int(k))
                }
            } else if let Some(shared) = self.try_shared_typed_coord(call, view, index, metadata)? {
                shared
            } else {
                self.typed_buffer_address(index, metadata)
            }
        } else {
            self.typed_buffer_address(index, metadata)
        };
        if matches!(tex.memory_access, MemoryAccess::ReadWrite) && self.uav_load_needs_fence(call) {
            // As the DXBC typed UAV load: see earlier writes.
            air.create_texture_fence(&tex, handle)?;
        }
        let at = TexelAt {
            pos: address,
            array_index: None,
            sample_or_face: None,
            level: Some(self.int(0)),
        };
        let (texel, _) = air.create_read(&tex, handle, &at, coherent)?;
        let elem = self.tcx().field(ty, 0).ok_or_else(|| unsupported(call))?;
        let mut fields = [None; 5];
        for (c, field) in (0..4_u64).zip(&mut fields) {
            *field = Some(self.cast(b.extract_element_u64(texel, c), elem));
        }
        fields[4] = Some(self.int(1));
        Ok(Some(self.aggregate(ty, &fields)))
    }

    /// A typed buffer write, the values at arguments 4..7 (`LowerTypedBufferStore`).
    fn typed_buffer_store(
        &self,
        call: Val<'cx>,
        view: &Handle<'_, 'cx>,
        index: Val<'cx>,
    ) -> Result<Option<Val<'cx>>, Error> {
        let b = self.b();
        let air = self.air();
        if let Some(d) = self.texture(view)? {
            let (tex, handle, metadata, coherent, _) = parts(d);
            let texel_ty = air.texel_type(&tex);
            let element = self
                .tcx()
                .element(texel_ty)
                .ok_or_else(|| unsupported(call))?;
            let mut texel = self.cx().undef(texel_ty);
            let signed_int = matches!(tex.sample_type, SampleType::Int);
            for c in 0..4_u32 {
                let value =
                    self.widen_uav_store_component(self.arg(call, 4 + c)?, element, signed_int);
                texel = b.insert_element_u64(texel, value, c.into());
            }
            let address = self.typed_buffer_address(index, metadata);
            let at = TexelAt {
                pos: address,
                array_index: None,
                sample_or_face: None,
                level: Some(self.int(0)),
            };
            air.create_write(&tex, handle, &at, texel, coherent)?;
        }
        Ok(None)
    }

    /// Caches `%addr0 = base + first_elem` per `(bb, metadata, base)`.
    fn typed_addr0(&self, metadata: Val<'cx>, base: Val<'cx>) -> Val<'cx> {
        if crate::module::wave3_opt_enabled()
            && let Some(cur_bb) = self.b().insert_block()
        {
            let key = (cur_bb.raw(), metadata.raw(), base.raw());
            if let Some(cached) = self.caches.lookup_dom(cur_bb.raw(), |bb| {
                self.caches
                    .typed_addr0_cache
                    .borrow()
                    .get(&(bb, metadata.raw(), base.raw()))
                    .copied()
            }) {
                return cached;
            }
            let first_elem = self.decode_low(metadata);
            let addr0 = self.b().add(base, first_elem);
            self.caches
                .typed_addr0_cache
                .borrow_mut()
                .insert(key, addr0);
            return addr0;
        }
        let first_elem = self.decode_low(metadata);
        self.b().add(base, first_elem)
    }

    /// Caches `%limit_k = usub.sat(%count, k)` in `%count`'s block (or `cur_bb`).
    fn typed_limit_k(&self, metadata: Val<'cx>, k: u32) -> Val<'cx> {
        let count = self.decode_high(metadata);
        if k == 0 {
            return count;
        }
        let i32_ty = self.tcx().int(32);
        if let Some(c) = count.const_u64() {
            return self
                .cx()
                .const_int(i32_ty, c.saturating_sub(u64::from(k)), false);
        }
        let Some(cur_bb) = self.b().insert_block() else {
            return self
                .b()
                .binary_intrinsic(b"llvm.usub.sat", count, self.int(k))
                .unwrap_or_else(|| {
                    let k_val = self.int(k);
                    let ok = self.b().icmp(sys::INT_UGT, count, k_val);
                    self.b().select(ok, self.b().sub(count, k_val), self.int(0))
                });
        };
        if let Some(cached) = self.caches.lookup_dom(cur_bb.raw(), |bb| {
            self.caches
                .typed_limit_cache
                .borrow()
                .get(&(bb, metadata.raw(), k))
                .copied()
        }) {
            return cached;
        }
        // SAFETY: `count` is a live LLVM value in this module.
        let count_is_inst = !unsafe { sys::is_a_instruction(count.raw()) }.is_null();
        let (target_bb, after_count) = if count_is_inst {
            // SAFETY: `count` is a live instruction.
            let bb = unsafe { sys::get_instruction_parent(count.raw()) };
            // SAFETY: `count` is a non-terminator instruction in `bb`.
            let next = unsafe { sys::get_next_instruction(count.raw()) };
            if !bb.is_null() && bb != cur_bb.raw() && !next.is_null() {
                (bb, super::lower::lift(self.cx(), next).ok())
            } else {
                (cur_bb.raw(), None)
            }
        } else {
            (cur_bb.raw(), None)
        };
        let limit_k = after_count.map_or_else(
            || {
                self.b()
                    .binary_intrinsic(b"llvm.usub.sat", count, self.int(k))
                    .unwrap_or_else(|| {
                        let k_val = self.int(k);
                        let ok = self.b().icmp(sys::INT_UGT, count, k_val);
                        self.b().select(ok, self.b().sub(count, k_val), self.int(0))
                    })
            },
            |next_inst| {
                let hoist_b = crate::llvm::Builder::new(self.cx());
                hoist_b.position_before(next_inst);
                hoist_b
                    .binary_intrinsic(b"llvm.usub.sat", count, self.int(k))
                    .unwrap_or_else(|| {
                        let k_val = self.int(k);
                        let ok = hoist_b.icmp(sys::INT_UGT, count, k_val);
                        hoist_b.select(ok, hoist_b.sub(count, k_val), self.int(0))
                    })
            },
        );
        self.caches
            .typed_limit_cache
            .borrow_mut()
            .insert((target_bb, metadata.raw(), k), limit_k);
        limit_k
    }

    /// Scans same-block hazard-free `TYPED_BUFFER` SRV loads sharing `base` for `0..=k_max`.
    fn try_shared_typed_coord(
        &self,
        first_call: Val<'cx>,
        view: &Handle<'_, 'cx>,
        index: Val<'cx>,
        metadata: Val<'cx>,
    ) -> Result<Option<Val<'cx>>, Error> {
        let cx = self.cx();
        let b = self.b();
        let (base, k_first) = split_add_nuw_const(cx, index).unwrap_or((index, 0));
        if k_first > 64 {
            return Ok(None);
        }
        let kind_coord0 = md_kind(cx, MD_TYPED_COORD0);
        let mut peers = Vec::new();
        let mut k_max = k_first;
        let mut has_zero = k_first == 0;
        // SAFETY: `first_call` is a live instruction in a basic block.
        let mut cur = unsafe { sys::get_next_instruction(first_call.raw()) };
        while !cur.is_null() {
            // SAFETY: `cur` is a live instruction of the basic block.
            let next = unsafe { sys::get_next_instruction(cur) };
            // SAFETY: `cur` is a live instruction of the basic block.
            let is_call = !unsafe { sys::is_a_call_inst(cur) }.is_null();
            if is_call {
                let op = op_code(cur);
                if is_barrier_op(op) {
                    break;
                }
                if op == op::BUFFER_LOAD
                    && !has_md(cur, kind_coord0)
                    && let Ok(other_call) = super::lower::lift(cx, cur)
                    && let Ok(other_view) = self.handle(other_call, 1)
                    && other_view.cls == view.cls
                    && other_view.range == view.range
                    && other_view.index.raw() == view.index.raw()
                    && other_view.resource.kind == resource_kind::TYPED_BUFFER
                {
                    let peer_idx = self.arg(other_call, 2)?;
                    let (peer_base, peer_k) =
                        split_add_nuw_const(cx, peer_idx).unwrap_or((peer_idx, 0));
                    if peer_base.raw() == base.raw() && peer_k <= 64 {
                        has_zero |= peer_k == 0;
                        k_max = k_max.max(peer_k);
                        peers.push(other_call.raw());
                    }
                }
            }
            cur = next;
        }
        if peers.is_empty() || !has_zero || !(1..=64).contains(&k_max) {
            return Ok(None);
        }
        let addr0 = self.typed_addr0(metadata, base);
        let limit_kmax = self.typed_limit_k(metadata, k_max);
        let ok = b.icmp(sys::INT_ULT, base, limit_kmax);
        let sentinel_bits = i32::try_from(k_max).map_or(u32::MAX, |k| (-(k + 1)).cast_unsigned());
        let sentinel = cx.const_int(addr0.ty(), u64::from(sentinel_bits), false);
        let coord0 = b.select(ok, addr0, sentinel);
        for peer_raw in peers {
            attach_value_md(cx, peer_raw, kind_coord0, coord0);
        }
        Ok(Some(if k_first == 0 {
            coord0
        } else {
            b.add(coord0, self.int(k_first))
        }))
    }

    /// A typed buffer's shifted index, `-1` out of range, or unguarded when bounds are off.
    fn typed_buffer_address(&self, index: Val<'cx>, metadata: Val<'cx>) -> Val<'cx> {
        let b = self.b();
        if crate::module::wave3_opt_enabled() && !bounds::off() {
            if bounds::per_component()
                && let Some((base, k)) = split_add_nuw_const(self.cx(), index)
            {
                let addr0 = self.typed_addr0(metadata, base);
                let addr_k = b.add(addr0, self.int(k));
                let limit_k = self.typed_limit_k(metadata, k);
                let oob = b.icmp(sys::INT_UGE, base, limit_k);
                return b.select(oob, self.cx().all_ones(addr_k.ty()), addr_k);
            }
            let oob = b.icmp(sys::INT_UGE, index, self.decode_high(metadata));
            let address = self.typed_addr0(metadata, index);
            return b.select(oob, self.cx().all_ones(address.ty()), address);
        }
        let oob = (!bounds::off()).then(|| b.icmp(sys::INT_UGE, index, self.decode_high(metadata)));
        let address = b.add(index, self.decode_low(metadata));
        oob.map_or(address, |oob| {
            b.select(oob, self.cx().all_ones(address.ty()), address)
        })
    }

    /// Texture loads, stores, atomics, samples, gathers and LODs (`LowerTexture`).
    ///
    /// Coordinates, array slice and sampler choice for a texture kind, as airconv's DXBC sample
    /// lowering builds them; DXIL's c0..c3 are undef where unused.
    fn texture_op(
        &self,
        opcode: u32,
        call: Val<'cx>,
        view: &Handle<'_, 'cx>,
    ) -> Result<Option<Val<'cx>>, Error> {
        let b = self.b();
        let air = self.air();
        let cx = self.cx();
        let tcx = self.tcx();
        let arg = |i| self.arg(call, i);
        let ty = call.ty();
        let Some(d) = self.texture(view)? else {
            let value = (tcx.kind(ty) != TyKind::Void).then(|| cx.null(ty));
            return Ok(value);
        };
        let (tex, handle, metadata, coherent, logical) = parts(d);
        let dims = dimensions(logical);
        let one_d = matches!(logical, Kind::Texture1d | Kind::Texture1dArray);
        let i32_ty = tcx.int(32);

        // Float coordinates from c0.. (sample/gather/lod) or integer positions (load/store).
        let vector = |first: u32, elem| -> Result<Val<'cx>, Error> {
            let mut v = cx.undef(tcx.vector(elem, dims));
            for i in 0..dims {
                let component = if one_d && i == 1 {
                    cx.null(elem)
                } else {
                    arg(first + i)?
                };
                v = b.insert_element_u64(v, component, i.into());
            }
            Ok(v)
        };
        let array_index = |first: u32| -> Result<Option<Val<'cx>>, Error> {
            if !is_array(logical) {
                return Ok(None);
            }
            let v = arg(first + array_component(logical))?;
            Ok(Some(if super::lower::is_fp(tcx, v.ty()) {
                self.clamp_array_index(v, metadata)?
            } else {
                v
            }))
        };
        // Texel offsets o0.. from argument `first` (`count` of them, the rest 0). Constants (undef
        // is 0) as immediates. Runtime ones, SM 6.7's programmable offsets and Gather's at any
        // model, pass through: wrapped to D3D's low 4 bits, sign-extended, when `wrap` (Load and
        // Sample*); Gather's unwrapped, as the DXBC path's gather4_po (spec 3.6). Constants wrap
        // too: from 6.7 DXC no longer checks their range. Answers whether all were constant.
        let offset_values = |first: u32, count: u32, wrap: bool| -> Result<_, Error> {
            let mut constant = true;
            let mut out = [self.int(0); 3];
            for (i, slot) in (0..3_u32).zip(&mut out) {
                let v = if i < count && !(one_d && i == 1) {
                    Some(arg(first + i)?)
                } else {
                    None
                };
                match v {
                    // SAFETY: a value of the module.
                    Some(v) if unsafe { sys::is_a_constant(v.raw()) }.is_null() => {
                        *slot = if wrap {
                            let shifted = b.shl(v, cx.const_int(v.ty(), 28, false));
                            b.ashr(shifted, cx.const_int(v.ty(), 28, false))
                        } else {
                            v
                        };
                        constant = false;
                    }
                    _ => {
                        let c =
                            v.map_or(0, |v| super::metadata::const_u32(v.raw(), 0).cast_signed());
                        let c = if wrap { ((c & 15) ^ 8) - 8 } else { c };
                        *slot = self.int(c.cast_unsigned());
                    }
                }
            }
            Ok((out, constant))
        };
        // The offsets as the texture kind's offset vector (`GetOffset`): all constant, today's
        // immediate form.
        let offsets = |first: u32, count: u32, wrap: bool| -> Result<Option<Val<'cx>>, Error> {
            let (v, constant) = offset_values(first, count, wrap)?;
            if !constant {
                return Ok(air.get_offset_values(&tex, v));
            }
            let immediates = v.map(|v| super::metadata::const_u32(v.raw(), 0).cast_signed());
            Ok(air.get_offset(&tex, immediates))
        };
        // The texel (vector or depth scalar) as the call's ResRet struct. No texel: the builder
        // has no form for this texture kind (a comparison of a 1D texture, which binds as a 2D
        // colour texture, never a depth one).
        let result =
            |texel: Result<(Val<'cx>, Val<'cx>), Error>| -> Result<Option<Val<'cx>>, Error> {
                let Ok((texel, _)) = texel else {
                    return Err(unsupported(call));
                };
                let elem = tcx.field(ty, 0).ok_or_else(|| unsupported(call))?;
                let vector = matches!(tcx.kind(texel.ty()), TyKind::Vector(..));
                let mut fields = [None; 5];
                for (c, field) in (0..4_u64).zip(&mut fields) {
                    let v = if vector {
                        b.extract_element_u64(texel, c)
                    } else {
                        texel
                    };
                    *field = Some(self.cast(v, elem));
                }
                // Status: fully mapped.
                fields[4] = Some(self.int(1));
                Ok(Some(self.aggregate(ty, &fields)))
            };

        match opcode {
            // (66, handle, i32 mipOrSample, i32 c0, c1, c2, i32 o0, o1, o2)
            op::TEXTURE_LOAD => {
                let pos = vector(3, i32_ty)?;
                // Added to pos, which `GetOffset` has no form for on multisampled kinds.
                let (immediates, _) = offset_values(6, dims, true)?;
                let mut offset = cx.undef(pos.ty());
                for (i, &immediate) in (0..u64::from(dims)).zip(&immediates) {
                    offset = b.insert_element_u64(offset, immediate, i);
                }
                let pos = b.add(pos, offset);
                let ms = is_multisampled(logical);
                if matches!(tex.memory_access, MemoryAccess::ReadWrite)
                    && self.uav_load_needs_fence(call)
                {
                    // See earlier writes, as the DXBC typed UAV load.
                    air.create_texture_fence(&tex, handle)?;
                }
                let at = TexelAt {
                    pos,
                    array_index: array_index(3)?,
                    sample_or_face: if ms { Some(arg(2)?) } else { None },
                    level: Some(if ms { self.int(0) } else { arg(2)? }),
                };
                return result(air.create_read(&tex, handle, &at, coherent));
            }
            // (67, handle, i32 c0, c1, c2, v0, v1, v2, v3, i8 mask)
            op::TEXTURE_STORE => {
                let pos = vector(2, i32_ty)?;
                let texel_ty = air.texel_type(&tex);
                let element = tcx.element(texel_ty).ok_or_else(|| unsupported(call))?;
                let mut texel = cx.undef(texel_ty);
                let signed_int = matches!(tex.sample_type, SampleType::Int);
                for c in 0..4_u32 {
                    let value = self.widen_uav_store_component(arg(5 + c)?, element, signed_int);
                    texel = b.insert_element_u64(texel, value, c.into());
                }
                let at = TexelAt {
                    pos,
                    array_index: array_index(2)?,
                    sample_or_face: None,
                    level: Some(self.int(0)),
                };
                air.create_write(&tex, handle, &at, texel, coherent)?;
                return Ok(None);
            }
            // (78, handle, i32 op, i32 c0, c1, c2, i32 value),
            // (79, handle, i32 c0, c1, c2, i32 compare, i32 value)
            op::ATOMIC_BIN_OP | op::ATOMIC_COMPARE_EXCHANGE => {
                let cas = opcode == op::ATOMIC_COMPARE_EXCHANGE;
                let first = if cas { 2 } else { 3 };
                let (pos, array) = if logical == Kind::TextureBuffer {
                    (self.typed_buffer_address(arg(first)?, metadata), None)
                } else {
                    (vector(first, i32_ty)?, array_index(first)?)
                };
                let splat = |v| b.vector_splat(4, v, c"");
                let old = if cas {
                    let cmp = splat(arg(5)?);
                    let new = splat(arg(6)?);
                    air.create_atomic_cmpxchg(&tex, handle, pos, cmp, new, array)
                        .map(|(old, _)| old)
                } else {
                    let op = atomic_op(const_arg(call, 2, 0));
                    air.create_texture_atomic_rmw(&tex, handle, op, pos, splat(arg(6)?), array)
                };
                // Not an integer texture.
                let old = old.map_err(|_| unsupported(call))?;
                return Ok(Some(b.extract_element_u64(old, 0)));
            }
            _ => {}
        }

        // Sampling and gathering: the sampler is argument 2, coordinates start at 3.
        let sampler_handle = self.handle(call, 2)?;
        let Some(samplers) = self.sampler_desc(&sampler_handle)? else {
            return Ok(Some(cx.null(ty)));
        };
        let cube = dims == 3 && logical != Kind::Texture3d;
        let sampler = if cube {
            samplers.cube_sampler
        } else {
            samplers.sampler
        };
        // The sampler's LOD bias (fold exact +0.0f to skip runtime add/exp2/splat/fmul).
        let zero_bias = samplers
            .metadata
            .const_u64()
            .is_some_and(|bits| bits.trailing_zeros() >= 32);
        let bias = if zero_bias {
            cx.const_real(tcx.float(), 0.0)
        } else {
            b.bitcast(b.trunc(samplers.metadata, i32_ty), tcx.float())
        };
        let is_pos_zero = |v: Val<'cx>| -> bool {
            // SAFETY: a live value of the module.
            if unsafe { sys::is_a_constant_fp(v.raw()) }.is_null() {
                return false;
            }
            let mut loses_info = 0;
            // SAFETY: a constant float; `loses_info` is writable.
            let value = unsafe { sys::const_real_get_double(v.raw(), &raw mut loses_info) };
            loses_info == 0 && value.to_bits() == 0
        };
        let precise = self.precise(call);
        let bias_is_zero = zero_bias || is_pos_zero(bias);
        let add_bias = |v: Val<'cx>| {
            if bias_is_zero {
                v
            } else {
                let _fmf = self.safe_fast_math_guard(call);
                b.fadd(v, bias)
            }
        };
        let coord = vector(3, tcx.float())?;
        let array = array_index(3)?;
        let at = |offset| SampleAt {
            coord,
            array_index: array,
            offset,
        };
        // Sample*'s o0..o2. Only there: Gather's argument 9 is its channel, and CalculateLOD's
        // arguments end at 6.
        let sample_offset = || offsets(7, dims, true);
        let min_lod = |shader_clamp: Val<'cx>| -> Result<Val<'cx>, Error> {
            let clamp = self.decode_min_lod_clamp(metadata);
            // SAFETY: a value of the module.
            if unsafe { sys::is_a_undef_value(shader_clamp.raw()) }.is_null() {
                return air.create_fp_bin_op(FpBinOp::Fmax, clamp, shader_clamp, true);
            }
            Ok(clamp)
        };
        // MacNeutron: D3D adds the sampler's MipLODBias to a gradient sample's LOD; Metal's
        // gradient sample takes no bias. Gradients scaled by 2^bias move the LOD by bias, also
        // past the anisotropy cap.
        let scaled = |(dx, dy): (Val<'cx>, Val<'cx>), lod_bias| -> Result<_, Error> {
            if is_pos_zero(lod_bias) {
                return Ok((dx, dy));
            }
            let factor = air.create_fp_un_op(FpUnOp::Exp2, lod_bias, !precise)?;
            let scale = b.vector_splat(dims, factor, c"");
            let _fmf = self.safe_fast_math_guard(call);
            let ddx = b.fmul(dx, scale);
            Ok((ddx, b.fmul(dy, scale)))
        };
        // SampleGrad's and SampleCmpGrad's ddx0..2 from argument `first`, ddy0..2 after them (a
        // 1D texture's y is 0).
        let gradients = |first: u32| -> Result<_, Error> {
            let zero = cx.const_real(tcx.float(), 0.0);
            let (mut ddx, mut ddy) = (cx.undef(coord.ty()), cx.undef(coord.ty()));
            for i in 0..dims {
                let x = if one_d && i == 1 {
                    zero
                } else {
                    arg(first + i)?
                };
                ddx = b.insert_element_u64(ddx, x, i.into());
                let y = if one_d && i == 1 {
                    zero
                } else {
                    arg(first + 3 + i)?
                };
                ddy = b.insert_element_u64(ddy, y, i.into());
            }
            scaled((ddx, ddy), bias)
        };
        // A compute shader has no implicit derivatives (spec 3.3): Sample, SampleBias, SampleCmp
        // and SampleCmpBias take the quad's coarse gradients of their coordinates through the
        // gradient path (`reference`: the comparisons').
        let compute = self.entry.kind == shader_kind::COMPUTE;
        let coarse = |lod_bias, shader_clamp, reference: Option<Val<'cx>>| {
            let (dx, dy) = scaled(self.coarse_gradients(coord)?, lod_bias)?;
            let grad = Gradient {
                dx,
                dy,
                min_lod: min_lod(shader_clamp)?,
            };
            let at = at(sample_offset()?);
            result(reference.map_or_else(
                || air.create_sample_grad(&tex, handle, sampler, &at, &grad),
                |reference| {
                    air.create_sample_cmp_grad(&tex, handle, sampler, &at, reference, &grad)
                },
            ))
        };

        match opcode {
            // (60, srv, sampler, c0..c3, o0..o2, clamp)
            op::SAMPLE => {
                if compute {
                    return coarse(bias, arg(10)?, None);
                }
                let at = at(sample_offset()?);
                let lod = Lod::BiasMin(bias, min_lod(arg(10)?)?);
                result(air.create_sample(&tex, handle, sampler, &at, &lod))
            }
            // (61, ..., bias, clamp)
            op::SAMPLE_BIAS => {
                let lod_bias = add_bias(arg(10)?);
                if compute {
                    return coarse(lod_bias, arg(11)?, None);
                }
                let at = at(sample_offset()?);
                let lod = Lod::BiasMin(lod_bias, min_lod(arg(11)?)?);
                result(air.create_sample(&tex, handle, sampler, &at, &lod))
            }
            // (62, ..., lod)
            op::SAMPLE_LEVEL => {
                let at = at(sample_offset()?);
                let lod = Lod::Level(add_bias(arg(10)?));
                result(air.create_sample(&tex, handle, sampler, &at, &lod))
            }
            // (63, ..., ddx0..2, ddy0..2, clamp)
            op::SAMPLE_GRAD => {
                let (dx, dy) = gradients(10)?;
                let min_lod = min_lod(arg(16)?)?;
                let at = at(sample_offset()?);
                let grad = Gradient { dx, dy, min_lod };
                result(air.create_sample_grad(&tex, handle, sampler, &at, &grad))
            }
            // (254, ..., compare, ddx0..2, ddy0..2, clamp); cubes take no offset
            op::SAMPLE_CMP_GRAD => {
                let (dx, dy) = gradients(11)?;
                let min_lod = min_lod(arg(17)?)?;
                let at = at(sample_offset()?);
                let grad = Gradient { dx, dy, min_lod };
                result(air.create_sample_cmp_grad(&tex, handle, sampler, &at, arg(10)?, &grad))
            }
            // (64, ..., compare, clamp)
            op::SAMPLE_CMP => {
                if compute {
                    return coarse(bias, arg(11)?, Some(arg(10)?));
                }
                let at = at(sample_offset()?);
                let lod = Lod::BiasMin(bias, min_lod(arg(11)?)?);
                result(air.create_sample_cmp(&tex, handle, sampler, &at, arg(10)?, &lod))
            }
            // (255, ..., compare, bias, clamp)
            op::SAMPLE_CMP_BIAS => {
                let lod_bias = add_bias(arg(11)?);
                if compute {
                    return coarse(lod_bias, arg(12)?, Some(arg(10)?));
                }
                let at = at(sample_offset()?);
                let lod = Lod::BiasMin(lod_bias, min_lod(arg(12)?)?);
                result(air.create_sample_cmp(&tex, handle, sampler, &at, arg(10)?, &lod))
            }
            // (65, ..., compare)
            op::SAMPLE_CMP_LEVEL_ZERO => {
                let at = at(sample_offset()?);
                let lod = Lod::Level(cx.const_real(tcx.float(), 0.0));
                result(air.create_sample_cmp(&tex, handle, sampler, &at, arg(10)?, &lod))
            }
            // (73, srv, sampler, c0..c3, i32 o0, o1, i32 channel)
            op::TEXTURE_GATHER => {
                let at = at(offsets(7, 2, false)?);
                result(air.create_gather(&tex, handle, sampler, &at, Some(arg(9)?)))
            }
            // (74, ..., i32 channel, float compare)
            op::TEXTURE_GATHER_CMP => {
                let reference = arg(10)?;
                let at = at(offsets(7, 2, false)?);
                result(air.create_gather_compare(&tex, handle, sampler, &at, reference))
            }
            // (81, srv, sampler, c0, c1, c2, i1 clamped)
            op::CALCULATE_LOD => {
                // ponytail: a cube in a compute shader keeps Metal's LOD (no derivatives in a
                // kernel); D3D's projection onto the major face when a shader needs it
                let clamped = const_arg(call, 6, 1) != 0;
                if !compute || cube {
                    let (lod, unclamped) =
                        air.create_calculate_lod(&tex, handle, sampler, coord)?;
                    return Ok(Some(if clamped { lod } else { unclamped }));
                }
                // Compute (spec 3.3): 0.5 log2 of the larger squared gradient in mip 0's texels;
                // clamped to the view's mips.
                let (ddx, ddy) = self.coarse_gradients(coord)?;
                let mut size = cx.undef(coord.ty());
                for (i, axis) in (0..dims).zip([Query::Width, Query::Height, Query::Depth]) {
                    let n = if one_d && i == 1 {
                        self.int(0)
                    } else {
                        air.create_texture_query(&tex, handle, axis, Some(self.int(0)))?
                    };
                    size = b.insert_element_u64(size, b.uitofp(n, tcx.float()), i.into());
                }
                let texels2 = |g| {
                    let t = {
                        let _fmf = self.safe_fast_math_guard(call);
                        b.fmul(g, size)
                    };
                    air.create_dot_product(t, t)
                };
                let x2 = texels2(ddx)?;
                let larger = air.create_fp_bin_op(FpBinOp::Fmax, x2, texels2(ddy)?, true)?;
                let log = air.create_fp_un_op(FpUnOp::Log2, larger, !precise)?;
                let mut lod = {
                    let _fmf = self.safe_fast_math_guard(call);
                    b.fmul(cx.const_real(tcx.float(), 0.5), log)
                };
                if clamped {
                    let mips = air.create_texture_query(
                        &tex,
                        handle,
                        Query::NumMipLevels,
                        Some(self.int(0)),
                    )?;
                    let top = b.uitofp(b.sub(mips, self.int(1)), tcx.float());
                    let floor = cx.const_real(tcx.float(), 0.0);
                    let low = air.create_fp_bin_op(FpBinOp::Fmax, lod, floor, true)?;
                    lod = air.create_fp_bin_op(FpBinOp::Fmin, low, top, true)?;
                }
                Ok(Some(lod))
            }
            _ => Err(unsupported(call)),
        }
    }

    /// `%dx.types.Dimensions {width, height, depth or array size, mips or samples}`.
    ///
    /// `LowerDimensions`, as the DXBC `resinfo`/`bufinfo` lowerings answer them.
    fn dimensions(
        &self,
        call: Val<'cx>,
        view: &Handle<'_, 'cx>,
    ) -> Result<Option<Val<'cx>>, Error> {
        let b = self.b();
        let air = self.air();
        let ty = call.ty();
        let kind = view.resource.kind;
        let zero = self.int(0);
        if kind == resource_kind::RAW_BUFFER || kind == resource_kind::STRUCTURED_BUFFER {
            let buffer = self.buffer(view)?;
            let mut size = buffer
                .and_then(|buffer| buffer.metadata)
                .map_or(zero, |metadata| self.decode_low(metadata));
            if kind == resource_kind::STRUCTURED_BUFFER && view.resource.stride != 0 {
                size = b.udiv(size, self.int(view.resource.stride));
            }
            let value = self.aggregate(ty, &[Some(size), Some(zero), Some(zero), Some(zero)]);
            return Ok(Some(value));
        }
        let Some(d) = self.texture(view)? else {
            return Ok(Some(self.cx().null(ty)));
        };
        let (tex, handle, metadata, _, logical) = parts(d);
        if kind == resource_kind::TYPED_BUFFER {
            let count = self.decode_high(metadata);
            let value = self.aggregate(ty, &[Some(count), Some(zero), Some(zero), Some(zero)]);
            return Ok(Some(value));
        }
        let mut level = self.arg(call, 2)?;
        // SAFETY: a value of the module.
        if !unsafe { sys::is_a_undef_value(level.raw()) }.is_null() {
            level = zero;
        }
        let query = |what, lod| air.create_texture_query(&tex, handle, what, Some(lod));
        let width = query(Query::Width, level)?;
        let (mut height, mut depth) = (zero, zero);
        if logical == Kind::Texture1dArray {
            height = query(Query::ArrayLength, zero)?;
        } else if logical != Kind::Texture1d {
            height = query(Query::Height, level)?;
        }
        if logical == Kind::Texture3d {
            depth = query(Query::Depth, level)?;
        } else if is_array(logical) && logical != Kind::Texture1dArray {
            depth = query(Query::ArrayLength, zero)?;
        }
        let last = if is_multisampled(logical) {
            query(Query::NumSamples, zero)?
        } else {
            query(Query::NumMipLevels, zero)?
        };
        Ok(Some(self.aggregate(
            ty,
            &[Some(width), Some(height), Some(depth), Some(last)],
        )))
    }

    /// Ops 78 and 79 with the i64 overload, under a lock from the device's table (`Atomic64`).
    ///
    /// A collision only serialises. Buffers (raw, structured, root and heap ones, and typed
    /// ones, which DXIL can only reach with atomics: their buffer's base comes from the
    /// descriptor, their first element from its metadata) are keyed by the element's device
    /// address, so every view of the same bytes takes the same lock, and their halves are read
    /// and written as relaxed 32-bit atomics. Textures (`R32G32_UINT`) are keyed by the texel's
    /// (x, y) alone, which every view of it agrees on, and read and written through the
    /// `<4 x i32>` texel (lo .x, hi .y) under device and texture fences, the write built on the
    /// read (which orders them) and a texture fence after it. A pixel shader's helper lanes (D3D
    /// gives them no UAV side effects, and a helper whose lock atomic were discarded could spin
    /// forever) and an out-of-bounds buffer element skip it and read 0; a texture out of bounds is
    /// left to Metal, as the 32-bit texture atomics are.
    fn atomic64(
        &self,
        opcode: u32,
        call: Val<'cx>,
        view: &Handle<'_, 'cx>,
    ) -> Result<Option<Val<'cx>>, Error> {
        let b = self.b();
        let air = self.air();
        let cx = self.cx();
        let tcx = self.tcx();
        let conv = self.conv;
        let arg = |i| self.arg(call, i);
        let kind = view.resource.kind;
        let raw = kind == resource_kind::RAW_BUFFER || kind == resource_kind::STRUCTURED_BUFFER;
        let texel = !raw && kind != resource_kind::TYPED_BUFFER;
        let (buffer, d) = if raw {
            (self.buffer(view)?, None)
        } else {
            (None, self.texture(view)?)
        };
        if buffer.is_none() && d.is_none() {
            // Unbound.
            return Ok(Some(cx.const_int(tcx.int(64), 0, false)));
        }
        if kind == resource_kind::TYPED_BUFFER
            && d.as_ref().is_some_and(|d| d.buffer_address.is_none())
        {
            return Err(unsupported(call));
        }
        let cas = opcode == op::ATOMIC_COMPARE_EXCHANGE;
        // (78, handle, op, c0, c1, c2, value); (79, handle, c0, c1, c2, compare, value)
        let coord = if cas { 2 } else { 3 };
        let (i32_ty, i64_ty) = (tcx.int(32), tcx.int(64));
        // A buffer's qword, null out of bounds; a texture's texel.
        let mut ptr = None;
        let mut texture = None;
        if let Some(buffer) = &buffer {
            let offset = if kind == resource_kind::STRUCTURED_BUFFER {
                b.add(
                    b.mul(arg(coord)?, self.int(view.resource.stride)),
                    arg(coord + 1)?,
                )
            } else {
                arg(coord)?
            };
            ptr = Some(self.element_pointer(buffer, offset, i64_ty));
        } else if let Some(d) = d {
            if texel {
                // c0.. as the texture ops': a 1D texture's y is 0, an array's slice its array
                // component.
                let (tex, handle, _, coherent, logical) = parts(d);
                let one_d = matches!(logical, Kind::Texture1d | Kind::Texture1dArray);
                let dims = dimensions(logical);
                let mut pos = cx.undef(tcx.vector(i32_ty, dims));
                for i in 0..dims {
                    let v = if one_d && i == 1 {
                        self.int(0)
                    } else {
                        arg(coord + i)?
                    };
                    pos = b.insert_element_u64(pos, v, i.into());
                }
                let array = if is_array(logical) {
                    Some(arg(coord + array_component(logical))?)
                } else {
                    None
                };
                texture = Some((tex, handle, coherent, pos, array));
            } else {
                // The qword index plus the first element of the buffer's base; out of bounds from
                // the view's element count.
                let base = req(d.buffer_address, "a typed buffer of no address")?;
                let qwords = b.bitcast(base, tcx.ptr(i64_ty, DEVICE));
                let index = b.zext(b.add(arg(coord)?, self.decode_low(d.metadata)), i64_ty);
                let element = b.gep(i64_ty, qwords, &[index]);
                let oob = b.icmp(sys::INT_UGE, arg(coord)?, self.decode_high(d.metadata));
                ptr = Some(b.select(oob, cx.null(element.ty()), element));
            }
        }
        // SAFETY: `call` is a live instruction in the module being lowered.
        let unused_result = unsafe { sys::get_first_use(call.raw()) }.is_null();
        let bin_op = atomic_op(const_arg(call, 2, 0));
        if conv.metal_version >= crate::abi::SM50_SHADER_METAL_320
            && !cas
            && !texel
            && unused_result
            && matches!(
                bin_op,
                sys::ATOMIC_RMW_BIN_OP_U_MIN | sys::ATOMIC_RMW_BIN_OP_U_MAX
            )
            && let Some(ptr) = ptr
        {
            let mut skip = b.is_null(ptr);
            if self.entry.kind == shader_kind::PIXEL {
                skip = b.or(skip, self.helper_thread()?);
            }
            let run = b.not(skip);
            let then = self.split_if_then(run, call)?;
            b.position_before(then);
            air.create_atomic_global_u64_minmax(bin_op, ptr, arg(6)?)?;
            b.position_before(call);
            return Ok(Some(cx.const_int(i64_ty, 0, false)));
        }
        let Some(locks) = conv.binding.atomic64_locks(air, conv.function)? else {
            return Err(unsupported(call));
        };
        let mut skip = ptr.map_or_else(|| air.get_bool(false), |ptr| b.is_null(ptr));
        if self.entry.kind == shader_kind::PIXEL {
            skip = b.or(skip, self.helper_thread()?);
        }
        let head = self.insert_block()?;
        let run = b.not(skip);
        let then = self.split_if_then(run, call)?;
        b.position_before(then);
        // The key, in 32-bit math: h = (the address's low 32 bits) >> 3, or x * 0x9E3779B1 + y;
        // h ^= h >> 16; lock h & (ATOMIC64_LOCKS - 1).
        let mut key = match (&texture, ptr) {
            (Some((_, _, _, pos, _)), _) => {
                let x = b.mul(b.extract_element_u64(*pos, 0), self.int(0x9E37_79B1));
                b.add(x, b.extract_element_u64(*pos, 1))
            }
            (None, Some(ptr)) => b.lshr(b.trunc(b.ptrtoint(ptr, i64_ty), i32_ty), self.int(3)),
            (None, None) => return Err(unsupported(call)),
        };
        key = b.and(
            b.xor(key, b.lshr(key, self.int(16))),
            self.int(ATOMIC64_LOCKS - 1),
        );
        let halves = ptr.filter(|_| !texel).map(|ptr| {
            let lo = b.bitcast(ptr, tcx.ptr(i32_ty, DEVICE));
            (lo, b.const_gep1_32(i32_ty, lo, 1))
        });
        let relaxed = sys::ATOMIC_ORDERING_MONOTONIC;
        let thirty_two = cx.const_int(i64_ty, 32, false);
        // One texel read, or the two halves; the value and the texel.
        let load = || -> Result<(Val<'cx>, Option<Val<'cx>>), Error> {
            let t = match &texture {
                Some((tex, handle, coherent, pos, array)) => {
                    let at = texel_at(*pos, *array, self.int(0));
                    Some(air.create_read(tex, *handle, &at, *coherent)?.0)
                }
                None => None,
            };
            let half = |i: u64| -> Result<Val<'cx>, Error> {
                if let Some(t) = t {
                    return Ok(b.zext(b.extract_element_u64(t, i), i64_ty));
                }
                let (lo, hi) = req_pair(halves)?;
                let word = b.aligned_load(i32_ty, if i == 0 { lo } else { hi }, 4);
                // SAFETY: a load just made.
                unsafe { sys::set_ordering(word.raw(), relaxed) };
                Ok(b.zext(word, i64_ty))
            };
            let low = half(0)?;
            Ok((b.or(low, b.shl(half(1)?, thirty_two)), t))
        };
        let store = |v: Val<'cx>, read: Option<Val<'cx>>| -> Result<(), Error> {
            let half = |i: u64| b.trunc(if i == 0 { v } else { b.lshr(v, thirty_two) }, i32_ty);
            if let Some((tex, handle, coherent, pos, array)) = &texture {
                // The texel read with lo and hi in .x and .y, then the texture fence. Built on
                // the read, so the write waits for it: the texture fence orders only a write
                // before a later read, a read before a later write to the same texel was measured
                // unordered (about 1 in 50 dispatches), and an Exchange's value doesn't use it.
                let mut t = req(read, "a texel atomic of no texel read")?;
                for i in 0..2 {
                    t = b.insert_element_u64(t, half(i), i);
                }
                let at = texel_at(*pos, *array, self.int(0));
                air.create_write(tex, *handle, &at, t, *coherent)?;
                air.create_texture_fence(tex, *handle)?;
                return Ok(());
            }
            let (lo, hi) = req_pair(halves)?;
            for i in 0..2 {
                let word = b.aligned_store(half(i), if i == 0 { lo } else { hi }, 4);
                // SAFETY: a store just made.
                unsafe { sys::set_ordering(word.raw(), relaxed) };
            }
            Ok(())
        };
        let flags = if texel {
            MemFlags::DEVICE.with(MemFlags::TEXTURE)
        } else {
            MemFlags::DEVICE
        };
        let lock = b.gep(i32_ty, locks, &[key]);
        let old = self.under_lock(then, lock, flags, ThreadScope::Device, |at| {
            let (value, read) = load()?;
            if cas {
                // Stores only on a 64-bit match (CompareStore: the same, its result unused).
                let matched = b.icmp(sys::INT_EQ, value, arg(5)?);
                // SAFETY: a condition and the section's branch it splits before.
                let store_then = self.val(unsafe {
                    sys::air_split_block_and_insert_if_then(matched.raw(), at.raw(), 0)
                })?;
                b.position_before(store_then);
                store(arg(6)?, read)?;
                b.position_before(at);
            } else {
                let op = atomic_op(const_arg(call, 2, 0));
                // SAFETY: the builder is positioned in the function built; the operands are of
                // its context.
                let next = unsafe {
                    sys::air_build_atomic_rmw_value(b.raw(), op, value.raw(), arg(6)?.raw())
                };
                if next.is_null() {
                    return Err(unsupported(call));
                }
                store(self.val(next)?, read)?;
            }
            Ok(value)
        })?;
        let end = self.insert_block()?;
        b.position_before(call);
        let result = b.phi(i64_ty);
        b.add_incoming(result, old, end);
        b.add_incoming(result, cx.const_int(i64_ty, 0, false), head);
        Ok(Some(result))
    }

    /// An array slice rounded, made an integer and clamped to the texture's (`ClampArrayIndex`).
    ///
    /// The DXBC converter's, which keeps it private.
    fn clamp_array_index(&self, value: Val<'cx>, metadata: Val<'cx>) -> Result<Val<'cx>, Error> {
        let air = self.air();
        let rounded = air.create_fp_un_op(FpUnOp::Rint, value, true)?;
        let integer = air.create_convert_to_signed(rounded)?;
        let positive = air.create_int_bin_op(IntBinOp::Max, integer, self.int(0), true)?;
        let max_index = self.b().sub(self.decode_high(metadata), self.int(1));
        air.create_int_bin_op(IntBinOp::Min, positive, max_index, true)
    }

    /// A descriptor metadata's low word: a raw buffer's byte length, a texture buffer's offset.
    ///
    /// `DecodeRawBufferByteLength`, `DecodeTextureBufferOffset`.
    fn decode_low(&self, metadata: Val<'cx>) -> Val<'cx> {
        if crate::module::wave3_opt_enabled()
            && let Some(cur_bb) = self.b().insert_block()
        {
            let key = (cur_bb.raw(), metadata.raw());
            if let Some(cached) = self.caches.lookup_dom(cur_bb.raw(), |bb| {
                self.caches
                    .meta_low_cache
                    .borrow()
                    .get(&(bb, metadata.raw()))
                    .copied()
            }) {
                return cached;
            }
            let val = self.b().trunc(metadata, self.tcx().int(32));
            self.caches.meta_low_cache.borrow_mut().insert(key, val);
            return val;
        }
        self.b().trunc(metadata, self.tcx().int(32))
    }

    /// A descriptor metadata's high word: a texture buffer's element count, an array's length.
    ///
    /// `DecodeTextureBufferElement`, `DecodeTextureArrayLength`.
    fn decode_high(&self, metadata: Val<'cx>) -> Val<'cx> {
        if crate::module::wave3_opt_enabled()
            && let Some(cur_bb) = self.b().insert_block()
        {
            let key = (cur_bb.raw(), metadata.raw());
            if let Some(cached) = self.caches.lookup_dom(cur_bb.raw(), |bb| {
                self.caches
                    .meta_high_cache
                    .borrow()
                    .get(&(bb, metadata.raw()))
                    .copied()
            }) {
                return cached;
            }
            let b = self.b();
            let thirty_two = self.cx().const_int(metadata.ty(), 32, false);
            let val = b.trunc(b.lshr(metadata, thirty_two), self.tcx().int(32));
            self.caches.meta_high_cache.borrow_mut().insert(key, val);
            return val;
        }
        let b = self.b();
        let thirty_two = self.cx().const_int(metadata.ty(), 32, false);
        b.trunc(b.lshr(metadata, thirty_two), self.tcx().int(32))
    }

    /// A texture's minimum LOD clamp, its metadata's low word as a float.
    ///
    /// `DecodeTextureMinLODClamp`.
    fn decode_min_lod_clamp(&self, metadata: Val<'cx>) -> Val<'cx> {
        if crate::module::wave3_opt_enabled()
            && let Some(cur_bb) = self.b().insert_block()
        {
            let key = (cur_bb.raw(), metadata.raw());
            if let Some(cached) = self.caches.lookup_dom(cur_bb.raw(), |bb| {
                self.caches
                    .min_lod_cache
                    .borrow()
                    .get(&(bb, metadata.raw()))
                    .copied()
            }) {
                return cached;
            }
            let val = self
                .b()
                .bitcast(self.decode_low(metadata), self.tcx().float());
            self.caches.min_lod_cache.borrow_mut().insert(key, val);
            return val;
        }
        self.b()
            .bitcast(self.decode_low(metadata), self.tcx().float())
    }

    fn uav_load_needs_fence(&self, call: Val<'cx>) -> bool {
        if !crate::module::wave3_opt_enabled() {
            return true;
        }
        self.uav_fences
            .as_ref()
            .is_none_or(|fences| fences.contains(&call.raw()))
    }

    fn widen_uav_store_component(
        &self,
        val: Val<'cx>,
        element: crate::llvm::Ty,
        signed_int: bool,
    ) -> Val<'cx> {
        let tcx = self.tcx();
        if signed_int
            && matches!(tcx.kind(val.ty()), TyKind::Int(w) if w < primitive_bits(tcx, element))
        {
            return self.b().sext(val, element);
        }
        self.cast(val, element)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum UavTarget {
    Static(usize, u32),
    DynamicRange(usize),
    Any,
}

impl UavTarget {
    const fn aliases(self, other: Self) -> bool {
        match (self, other) {
            (Self::Any, _) | (_, Self::Any) => true,
            (Self::DynamicRange(a), Self::DynamicRange(b) | Self::Static(b, _))
            | (Self::Static(a, _), Self::DynamicRange(b)) => a == b,
            (Self::Static(a, ia), Self::Static(b, ib)) => a == b && ia == ib,
        }
    }
}

fn classify_uav_handle(
    entry: &EntryInfo,
    handle: sys::ValueRef,
    typed_or_texture_only: bool,
) -> Option<UavTarget> {
    let Ok(info) = resolve_handle(entry, handle) else {
        return Some(UavTarget::Any);
    };
    if info.cls != resource_class::UAV {
        return None;
    }
    let Some(res) = entry.resources.get(info.resource) else {
        return Some(UavTarget::Any);
    };
    if typed_or_texture_only
        && matches!(
            res.kind,
            resource_kind::RAW_BUFFER | resource_kind::STRUCTURED_BUFFER
        )
    {
        return None;
    }
    if res.flags.contains(ResourceFlags::HEAP) {
        return Some(UavTarget::Any);
    }
    // SAFETY: `info.index` is null or a live LLVM value of the module.
    if info.index.is_null() || unsafe { sys::is_a_constant_int(info.index) }.is_null() {
        Some(UavTarget::DynamicRange(info.resource))
    } else {
        Some(UavTarget::Static(
            info.resource,
            metadata::const_u32(info.index, 0),
        ))
    }
}

/// Computes `ReadWrite` UAV loads whose CFG entry or prior block ops reach a UAV write.
#[must_use]
pub fn compute_uav_fences(
    entry: &EntryInfo,
    blocks: &[sys::BasicBlockRef],
) -> FxHashSet<sys::ValueRef> {
    let mut block_index = FxHashMap::default();
    for (idx, &bb) in blocks.iter().enumerate() {
        block_index.insert(bb, idx);
    }

    let mut targets: Vec<UavTarget> = Vec::new();
    let mut target_ids: FxHashMap<UavTarget, usize> = FxHashMap::default();
    let mut intern_target = |t: UavTarget| -> usize {
        if let Some(&id) = target_ids.get(&t) {
            return id;
        }
        let id = targets.len();
        targets.push(t);
        target_ids.insert(t, id);
        id
    };

    let mut block_writes: Vec<Vec<usize>> = vec![Vec::new(); blocks.len()];
    let mut candidate_loads: Vec<(usize, sys::ValueRef, UavTarget)> = Vec::new();
    let mut fences = FxHashSet::default();

    for (bb_idx, &bb) in blocks.iter().enumerate() {
        let mut seen_in_block: Vec<UavTarget> = Vec::new();
        // SAFETY: `bb` is a basic block of the function being lowered.
        let mut inst = unsafe { sys::get_first_instruction(bb) };
        while !inst.is_null() {
            if metadata::is_call(inst) {
                match op_code(inst) {
                    op::TEXTURE_STORE
                    | op::BUFFER_STORE
                    | op::ATOMIC_BIN_OP
                    | op::ATOMIC_COMPARE_EXCHANGE => {
                        if let Some(target) = classify_uav_handle(entry, raw_arg(inst, 1), true) {
                            if !seen_in_block.contains(&target) {
                                seen_in_block.push(target);
                            }
                            let tid = intern_target(target);
                            if let Some(writes) = block_writes.get_mut(bb_idx)
                                && !writes.contains(&tid)
                            {
                                writes.push(tid);
                            }
                        }
                    }
                    op::TEXTURE_LOAD | op::BUFFER_LOAD => {
                        if let Some(target) = classify_uav_handle(entry, raw_arg(inst, 1), true) {
                            if seen_in_block.iter().any(|w| w.aliases(target)) {
                                fences.insert(inst);
                            } else {
                                candidate_loads.push((bb_idx, inst, target));
                            }
                        }
                    }
                    _ => {}
                }
            }
            // SAFETY: `inst` is a live instruction in `bb`.
            inst = unsafe { sys::get_next_instruction(inst) };
        }
    }

    if targets.is_empty() || candidate_loads.is_empty() {
        return fences;
    }

    // Standard CFG BFS from every write block's successors so straight-line load-then-store stays
    // unfenced while loop back-edges carry writes back to block entry.
    let mut succs: Vec<Vec<usize>> = Vec::with_capacity(blocks.len());
    for &bb in blocks {
        let mut s = Vec::new();
        // SAFETY: `bb` is a live basic block of the function.
        let term = unsafe { sys::get_basic_block_terminator(bb) };
        if !term.is_null() {
            // SAFETY: `term` is a terminator instruction.
            let n = unsafe { sys::get_num_successors(term) };
            for i in 0..n {
                // SAFETY: `i < n`.
                let succ_bb = unsafe { sys::get_successor(term, i) };
                if let Some(&idx) = block_index.get(&succ_bb) {
                    s.push(idx);
                }
            }
        }
        succs.push(s);
    }

    let num_targets = targets.len();
    let mut reachable = vec![false; blocks.len() * num_targets];
    let mut queue = VecDeque::new();
    for tid in 0..num_targets {
        for (bb_idx, writes) in block_writes.iter().enumerate() {
            if writes.contains(&tid)
                && let Some(edges) = succs.get(bb_idx)
            {
                for &s in edges {
                    if let Some(slot) = reachable.get_mut(s * num_targets + tid)
                        && !*slot
                    {
                        *slot = true;
                        queue.push_back(s);
                    }
                }
            }
        }
        while let Some(cur) = queue.pop_front() {
            if let Some(edges) = succs.get(cur) {
                for &s in edges {
                    if let Some(slot) = reachable.get_mut(s * num_targets + tid)
                        && !*slot
                    {
                        *slot = true;
                        queue.push_back(s);
                    }
                }
            }
        }
    }

    for (bb_idx, inst, load_target) in candidate_loads {
        let base = bb_idx * num_targets;
        if targets.iter().enumerate().any(|(tid, target)| {
            reachable.get(base + tid).copied().unwrap_or(false) && target.aliases(load_target)
        }) {
            fences.insert(inst);
        }
    }

    fences
}

/// A texture descriptor's AIR description, handle, metadata, coherence and declared kind.
const fn parts(d: TextureDescriptor<'_>) -> (Texture, Val<'_>, Val<'_>, bool, Kind) {
    (
        Texture {
            kind: air_kind(d.kind),
            sample_type: d.sample_type,
            memory_access: d.memory_access,
        },
        d.handle,
        d.metadata,
        d.global_coherent,
        d.kind_logical,
    )
}

/// A read or write of the texel at `pos`, its slice `array`, level `level`.
const fn texel_at<'cx>(pos: Val<'cx>, array: Option<Val<'cx>>, level: Val<'cx>) -> TexelAt<'cx> {
    TexelAt {
        pos,
        array_index: array,
        sample_or_face: None,
        level: Some(level),
    }
}

/// The buffer halves of a 64-bit lock path's qword.
fn req_pair<'cx>(halves: Option<(Val<'cx>, Val<'cx>)>) -> Result<(Val<'cx>, Val<'cx>), Error> {
    halves.ok_or_else(|| crate::dxbc::converter::invalid("a buffer qword of no halves"))
}

/// Whether a declared kind has an array slice (`IsArray`).
const fn is_array(k: Kind) -> bool {
    matches!(
        k,
        Kind::Texture1dArray
            | Kind::Texture2dArray
            | Kind::Depth2dArray
            | Kind::TextureCubeArray
            | Kind::DepthCubeArray
            | Kind::Texture2dMsArray
            | Kind::Depth2dMsArray
    )
}

/// Whether a declared kind is multisampled (`IsMultisampled`).
const fn is_multisampled(k: Kind) -> bool {
    matches!(
        k,
        Kind::Texture2dMs | Kind::Texture2dMsArray | Kind::Depth2dMs | Kind::Depth2dMsArray
    )
}

/// The components of the position or coordinate vector (`Dimensions`).
///
/// 1D textures are 2D in Metal here, as the DXBC path treats them.
const fn dimensions(k: Kind) -> u32 {
    match k {
        Kind::Texture3d
        | Kind::TextureCube
        | Kind::DepthCube
        | Kind::TextureCubeArray
        | Kind::DepthCubeArray => 3,
        _ => 2,
    }
}

/// The component of c0..c3 holding the array slice (`ArrayComponent`).
const fn array_component(k: Kind) -> u32 {
    match k {
        Kind::Texture1dArray => 1,
        Kind::TextureCubeArray | Kind::DepthCubeArray => 3,
        _ => 2,
    }
}

/// DXIL's atomic operation codes (`DXIL.rst`, `AtomicBinOpCode`) as LLVM's (`AtomicOp`).
///
/// A code past the last reads as `Xchg`, the table's last.
const fn atomic_op(code: u32) -> sys::AtomicRMWBinOp {
    match code {
        0 => sys::ATOMIC_RMW_BIN_OP_ADD,
        1 => sys::ATOMIC_RMW_BIN_OP_AND,
        2 => sys::ATOMIC_RMW_BIN_OP_OR,
        3 => sys::ATOMIC_RMW_BIN_OP_XOR,
        4 => sys::ATOMIC_RMW_BIN_OP_MIN,
        5 => sys::ATOMIC_RMW_BIN_OP_MAX,
        6 => sys::ATOMIC_RMW_BIN_OP_U_MIN,
        7 => sys::ATOMIC_RMW_BIN_OP_U_MAX,
        _ => sys::ATOMIC_RMW_BIN_OP_XCHG,
    }
}

/// Clamps/rejects DXIL buffer alignment exceeding LLVM's `Value::MaximumAlignment` (`1 << 29`).
const fn sanitize_buffer_alignment(raw_align: u32) -> u32 {
    if raw_align.is_power_of_two() && raw_align <= (1 << 29) {
        raw_align
    } else {
        1
    }
}

/// Returns the effective byte alignment for a `StructuredBuffer` or raw buffer load.
///
/// Raises `StructuredBuffer` alignment up to 16 bytes from `stride | const_element_offset` when
/// Wave 3 optimizations are enabled.
fn effective_struct_load_alignment(
    view: &Handle<'_, '_>,
    call: Val<'_>,
    alignment: Option<u32>,
    elem_size: u32,
) -> u32 {
    let base_align = sanitize_buffer_alignment(alignment.unwrap_or(elem_size));
    if !crate::module::wave3_opt_enabled()
        || view.resource.kind != resource_kind::STRUCTURED_BUFFER
        || view.resource.stride == 0
    {
        return base_align;
    }
    let Some(c_eoff) = const_i32_val(metadata::arg(call.raw(), 3)) else {
        return base_align;
    };
    let tz = (view.resource.stride | c_eoff).trailing_zeros().min(4);
    base_align.max(1_u32 << tz)
}

/// Vector lane count for a raw/structured buffer load or store.
///
/// Returns `Some(lanes)` when alignment and element size permit a single wide vector access.
const fn raw_vector_lanes(mask: u32, size: u32, align: u32, elem_bits: u32) -> Option<u32> {
    if align < size || size == 0 || elem_bits > 32 {
        return None;
    }
    match mask {
        0b1111 => Some(4),
        0b0111 if size == 4 && align >= 4 => Some(3),
        0b0011 => Some(2),
        _ => None,
    }
}

/// The components of a `ResRet` the shader reads (`ExtractedComponents`).
///
/// SM 6.0/6.1 `BufferLoad` names all four: one bounds check covering all of them would zero a
/// load of a view's last dword. Any use but an `extractvalue` of a component: all four.
fn extracted_components(call: Val<'_>) -> u32 {
    let mut mask = 0;
    // SAFETY: a call of the module.
    let mut next_use = unsafe { sys::get_first_use(call.raw()) };
    while !next_use.is_null() {
        // SAFETY: a use of the call.
        let user = unsafe { sys::get_user(next_use) };
        // SAFETY: as above.
        next_use = unsafe { sys::get_next_use(next_use) };
        // SAFETY: a value of the module.
        let extract = !unsafe { sys::is_a_extract_value_inst(user) }.is_null();
        // SAFETY: an `extractvalue`, which has indices.
        if !extract || unsafe { sys::get_num_indices(user) } != 1 {
            return 0xf;
        }
        // SAFETY: an `extractvalue` of one index.
        let indices = unsafe { sys::get_indices(user) };
        // SAFETY: LLVM answers its one index.
        let index = unsafe { *indices };
        if index < 4 {
            mask |= 1 << index;
        }
    }
    if mask == 0 { 1 } else { mask }
}

/// Candidate same-element `StructuredBuffer` load metadata.
struct StructElemLoad<'cx> {
    ty: crate::llvm::Ty,
    elem: crate::llvm::Ty,
    mask: u32,
    align: u32,
    raw_index_arg: Val<'cx>,
    c_eoff: u32,
}

/// Forward peer load found in the same basic block for a `StructuredBuffer` element.
struct StructPeer<'cx> {
    call: Val<'cx>,
    value_safe: bool,
    elem: crate::llvm::Ty,
    c_eoff: u32,
    mask: u32,
}

const fn is_barrier_op(opcode: u32) -> bool {
    matches!(
        opcode,
        op::BARRIER
            | op::BARRIER_BY_MEMORY_TYPE
            | op::BARRIER_BY_MEMORY_HANDLE
            | op::BARRIER_BY_NODE_RECORD_HANDLE
    )
}

const fn is_uav_write_op(opcode: u32) -> bool {
    matches!(
        opcode,
        op::RAW_BUFFER_STORE
            | op::BUFFER_STORE
            | op::TEXTURE_STORE
            | op::BUFFER_UPDATE_COUNTER
            | op::ATOMIC_BIN_OP
            | op::ATOMIC_COMPARE_EXCHANGE
    )
}

fn is_addrspace1_ptr(ptr: sys::ValueRef) -> bool {
    if ptr.is_null() {
        return false;
    }
    // SAFETY: `ptr` is a live value of the module.
    let ty = unsafe { sys::type_of(ptr) };
    // SAFETY: `ty` is a live type of the module.
    let kind = unsafe { sys::get_type_kind(ty) };
    kind == sys::POINTER_TYPE_KIND
        // SAFETY: `ty` is a pointer type of the module.
        && unsafe { sys::get_pointer_address_space(ty) } == DEVICE
}

fn is_addrspace1_write_inst(inst: sys::ValueRef) -> bool {
    // SAFETY: `inst` is a live instruction of the module.
    if !unsafe { sys::is_a_store_inst(inst) }.is_null() {
        // SAFETY: `StoreInst` operand 1 is the destination pointer.
        return is_addrspace1_ptr(unsafe { sys::get_operand(inst, 1) });
    }
    // SAFETY: `inst` is a live instruction of the module.
    let is_rmw = !unsafe { sys::is_a_atomic_rmw_inst(inst) }.is_null();
    // SAFETY: `inst` is a live instruction of the module.
    let is_cx = !unsafe { sys::is_a_atomic_cmp_xchg_inst(inst) }.is_null();
    if is_rmw || is_cx {
        // SAFETY: `AtomicRMWInst` and `AtomicCmpXchgInst` hold the pointer in operand 0.
        return is_addrspace1_ptr(unsafe { sys::get_operand(inst, 0) });
    }
    false
}

fn covered_dword_bits(rel_byte_off: u32, mask: u32) -> u8 {
    let lane_base = rel_byte_off / 4;
    let mut bits = 0_u8;
    for c in 0..4_u32 {
        if (mask & (1 << c)) != 0 && lane_base + c < 8 {
            bits |= 1_u8 << (lane_base + c);
        }
    }
    bits
}

/// Returns the LLVM metadata kind ID for `name` in `cx`.
fn md_kind(cx: &crate::llvm::Context, name: &[u8]) -> u32 {
    let len = u32::try_from(name.len()).unwrap_or(0);
    // SAFETY: `cx` is live; `name` holds `len` bytes.
    unsafe { sys::get_md_kind_id_in_context(cx.raw(), name.as_ptr().cast(), len) }
}

/// Returns whether `inst` currently carries metadata attachment `kind`.
fn has_md(inst: sys::ValueRef, kind: u32) -> bool {
    // SAFETY: `inst` is a live instruction of the module.
    !unsafe { sys::get_metadata(inst, kind) }.is_null()
}

/// Attaches a single-operand `ValueAsMetadata` node `!{val}` to `target`.
fn attach_value_md(cx: &crate::llvm::Context, target: sys::ValueRef, kind: u32, val: Val<'_>) {
    let md = cx.md_node(&[val.as_metadata()]);
    // SAFETY: `cx` is live and `md` is a valid metadata node of `cx`.
    let md_val = unsafe { sys::metadata_as_value(cx.raw(), md) };
    // SAFETY: `target` is a live instruction of `cx` and `md_val` wraps `!{val}`.
    unsafe { sys::set_metadata(target, kind, md_val) };
}

/// Reads and clears a single-operand `ValueAsMetadata` node from `target`.
fn take_value_md<'cx>(
    cx: &'cx crate::llvm::Context,
    target: sys::ValueRef,
    kind_name: &[u8],
) -> Result<Option<Val<'cx>>, Error> {
    let kind = md_kind(cx, kind_name);
    // SAFETY: `target` is a live instruction of `cx`.
    let md_val = unsafe { sys::get_metadata(target, kind) };
    if md_val.is_null() {
        return Ok(None);
    }
    // SAFETY: `md_val` is an `MDNode` metadata value attached to `target`.
    let count = unsafe { sys::get_md_node_num_operands(md_val) };
    let mut md_operand = core::ptr::null_mut();
    if count == 1 {
        // SAFETY: `md_val` has 1 operand and `md_operand` is writable.
        unsafe { sys::get_md_node_operands(md_val, &raw mut md_operand) };
    }
    // SAFETY: clearing metadata attachment `kind` on live `target`.
    unsafe { sys::set_metadata(target, kind, core::ptr::null_mut()) };
    if md_operand.is_null() {
        return Ok(None);
    }
    let mut val = core::ptr::null_mut();
    // SAFETY: `md_operand` is `MetadataAsValue(ValueAsMetadata)`; `get_md_node_operands` unwraps it.
    unsafe { sys::get_md_node_operands(md_operand, &raw mut val) };
    if val.is_null() {
        return Ok(None);
    }
    Ok(Some(super::lower::lift(cx, val)?))
}

/// Extracts a `u32` value when `v` is an `i32`-compatible `ConstantInt`.
fn const_i32_val(v: sys::ValueRef) -> Option<u32> {
    if v.is_null() {
        return None;
    }
    // SAFETY: `v` is a live value of the module.
    if unsafe { sys::is_a_constant_int(v) }.is_null() {
        return None;
    }
    // SAFETY: `v` is verified to be a `ConstantInt`.
    let z = unsafe { sys::const_int_get_z_ext_value(v) };
    u32::try_from(z).ok()
}

/// Access mode flags for [`Lowering::load_from_base`].
struct BufferLoadMode {
    global_coherent: bool,
    invariant: bool,
}

const fn clone_cbuffer_descriptor<'cx>(
    d: &ConstantBufferDescriptor<'cx>,
) -> ConstantBufferDescriptor<'cx> {
    ConstantBufferDescriptor { pointer: d.pointer }
}

const fn clone_sampler_descriptor<'cx>(d: &SamplerDescriptor<'cx>) -> SamplerDescriptor<'cx> {
    SamplerDescriptor {
        sampler: d.sampler,
        cube_sampler: d.cube_sampler,
        metadata: d.metadata,
    }
}

const fn clone_buffer_descriptor<'cx>(d: &BufferDescriptor<'cx>) -> BufferDescriptor<'cx> {
    BufferDescriptor {
        pointer: d.pointer,
        metadata: d.metadata,
        structure_stride: d.structure_stride,
        global_coherent: d.global_coherent,
    }
}

const fn clone_texture_descriptor<'cx>(d: &TextureDescriptor<'cx>) -> TextureDescriptor<'cx> {
    TextureDescriptor {
        handle: d.handle,
        metadata: d.metadata,
        global_coherent: d.global_coherent,
        kind: d.kind,
        kind_logical: d.kind_logical,
        memory_access: d.memory_access,
        sample_type: match d.sample_type {
            SampleType::Float => SampleType::Float,
            SampleType::Int => SampleType::Int,
            SampleType::Uint => SampleType::Uint,
        },
        buffer_address: d.buffer_address,
    }
}

/// Conservative bitmask of low bits guaranteed to be zero in an `i32` value.
fn known_low_zero_mask(val: sys::ValueRef, depth: u32) -> u32 {
    if depth == 0 || val.is_null() {
        return 0;
    }
    // SAFETY: `val` is a live value of the module.
    if !unsafe { sys::is_a_constant_int(val) }.is_null() {
        // SAFETY: `val` is verified to be a `ConstantInt`.
        let z = unsafe { sys::const_int_get_z_ext_value(val) };
        return u32::try_from(z & u64::from(u32::MAX)).map_or(0, |v| !v);
    }
    // SAFETY: `val` is a live value of the module.
    if unsafe { sys::is_a_instruction(val) }.is_null() {
        return 0;
    }
    // SAFETY: `val` is a live instruction.
    if unsafe { sys::get_num_operands(val) } < 2 {
        return 0;
    }
    // SAFETY: `val` is a live instruction.
    let op = unsafe { sys::get_instruction_opcode(val) };
    // SAFETY: `val` has at least 2 operands.
    let lhs = unsafe { sys::get_operand(val, 0) };
    // SAFETY: `val` has at least 2 operands.
    let rhs = unsafe { sys::get_operand(val, 1) };
    match op {
        sys::SHL => {
            if let Some(k) = const_i32_val(rhs)
                && (1..32).contains(&k)
            {
                ((1_u32 << k) - 1) | known_low_zero_mask(lhs, depth - 1).wrapping_shl(k)
            } else {
                0
            }
        }
        sys::AND => known_low_zero_mask(lhs, depth - 1) | known_low_zero_mask(rhs, depth - 1),
        sys::OR | sys::XOR => {
            known_low_zero_mask(lhs, depth - 1) & known_low_zero_mask(rhs, depth - 1)
        }
        sys::MUL => {
            if let Some(s) = const_i32_val(rhs).or_else(|| const_i32_val(lhs))
                && s != 0
            {
                let tz = s.trailing_zeros();
                if tz == 0 { 0 } else { (1_u32 << tz) - 1 }
            } else {
                0
            }
        }
        _ => 0,
    }
}

/// Conservative upper bound of an unsigned 32-bit `i32` value (`u32::MAX` when unknown).
fn known_max_u32(val: sys::ValueRef, depth: u32) -> u32 {
    if depth == 0 || val.is_null() {
        return u32::MAX;
    }
    if let Some(c) = const_i32_val(val) {
        return c;
    }
    // SAFETY: `val` is a live value of the module.
    if unsafe { sys::is_a_instruction(val) }.is_null() {
        return u32::MAX;
    }
    // SAFETY: `val` is a live instruction.
    let op = unsafe { sys::get_instruction_opcode(val) };
    // SAFETY: `val` is a live instruction.
    let n_ops = unsafe { sys::get_num_operands(val) };
    if op == sys::Z_EXT && n_ops >= 1 {
        // SAFETY: `val` has at least 1 operand.
        let src = unsafe { sys::get_operand(val, 0) };
        // SAFETY: `src` is a live value.
        let src_ty = unsafe { sys::type_of(src) };
        // SAFETY: `src_ty` is a live type.
        if unsafe { sys::get_type_kind(src_ty) } == sys::INTEGER_TYPE_KIND {
            // SAFETY: `src_ty` is an integer type.
            let bits = unsafe { sys::get_int_type_width(src_ty) };
            if bits == 0 {
                return 0;
            }
            if bits < 32 {
                return (1_u32 << bits) - 1;
            }
            return known_max_u32(src, depth - 1);
        }
        return u32::MAX;
    }
    if n_ops < 2 {
        return u32::MAX;
    }
    // SAFETY: `val` has at least 2 operands.
    let lhs = unsafe { sys::get_operand(val, 0) };
    // SAFETY: `val` has at least 2 operands.
    let rhs = unsafe { sys::get_operand(val, 1) };
    match op {
        sys::L_SHR => {
            if let Some(s) = const_i32_val(rhs)
                && (1..32).contains(&s)
            {
                known_max_u32(lhs, depth - 1) >> s
            } else {
                u32::MAX
            }
        }
        sys::AND => known_max_u32(lhs, depth - 1).min(known_max_u32(rhs, depth - 1)),
        sys::U_REM => {
            if let Some(m) = const_i32_val(rhs)
                && m > 0
            {
                m - 1
            } else {
                u32::MAX
            }
        }
        sys::ADD => {
            let sum =
                u64::from(known_max_u32(lhs, depth - 1)) + u64::from(known_max_u32(rhs, depth - 1));
            u32::try_from(sum).unwrap_or(u32::MAX)
        }
        sys::OR => {
            let lhs_max = known_max_u32(lhs, depth - 1);
            let rhs_max = known_max_u32(rhs, depth - 1);
            if (lhs_max & rhs_max) == 0 {
                lhs_max | rhs_max
            } else {
                let combined = u64::from(lhs_max) | u64::from(rhs_max);
                if combined == 0 {
                    0
                } else {
                    let bits = 64 - combined.leading_zeros();
                    if bits >= 32 {
                        u32::MAX
                    } else {
                        u32::try_from((1_u64 << bits) - 1).unwrap_or(u32::MAX)
                    }
                }
            }
        }
        sys::SHL => {
            if let Some(s) = const_i32_val(rhs)
                && s < 32
            {
                let shifted = u64::from(known_max_u32(lhs, depth - 1)) << s;
                u32::try_from(shifted).unwrap_or(u32::MAX)
            } else {
                u32::MAX
            }
        }
        sys::MUL => {
            let prod = u64::from(known_max_u32(lhs, depth - 1))
                .saturating_mul(u64::from(known_max_u32(rhs, depth - 1)));
            u32::try_from(prod).unwrap_or(u32::MAX)
        }
        _ => u32::MAX,
    }
}

/// Splits a binary op with one non-constant `i32` operand and one constant `i32` operand.
fn split_commuted_i32_const(
    cx: &crate::llvm::Context,
    lhs_raw: sys::ValueRef,
    rhs_raw: sys::ValueRef,
) -> Option<(Val<'_>, u32)> {
    // SAFETY: `lhs_raw` is a live value.
    let lhs_is_const = !unsafe { sys::is_a_constant_int(lhs_raw) }.is_null();
    // SAFETY: `rhs_raw` is a live value.
    let rhs_is_const = !unsafe { sys::is_a_constant_int(rhs_raw) }.is_null();
    let (base_raw, c_off) = if !lhs_is_const && let Some(c) = const_i32_val(rhs_raw) {
        (lhs_raw, c)
    } else if !rhs_is_const && let Some(c) = const_i32_val(lhs_raw) {
        (rhs_raw, c)
    } else {
        return None;
    };
    let base_val = super::lower::lift(cx, base_raw).ok()?;
    if cx.tcx().int_bits(base_val.ty()) != Some(32) {
        return None;
    }
    Some((base_val, c_off))
}

/// Splits a non-wrapping `add`/`or` `i32` offset with `0 < C <= 65536` and dynamic `%base`.
fn split_add_nuw_const<'cx>(
    cx: &'cx crate::llvm::Context,
    val: Val<'cx>,
) -> Option<(Val<'cx>, u32)> {
    // SAFETY: `val` is a live value of `cx`.
    if unsafe { sys::is_a_instruction(val.raw()) }.is_null() {
        return None;
    }
    // SAFETY: `val` is a live instruction.
    if unsafe { sys::get_num_operands(val.raw()) } != 2 {
        return None;
    }
    // SAFETY: `val` is a live instruction.
    let op = unsafe { sys::get_instruction_opcode(val.raw()) };
    if op != sys::ADD && op != sys::OR {
        return None;
    }
    // SAFETY: `val` has 2 operands.
    let lhs_raw = unsafe { sys::get_operand(val.raw(), 0) };
    // SAFETY: `val` has 2 operands.
    let rhs_raw = unsafe { sys::get_operand(val.raw(), 1) };
    let (base_val, c_off) = split_commuted_i32_const(cx, lhs_raw, rhs_raw)?;
    if !(1..=65536).contains(&c_off) {
        return None;
    }
    // SAFETY: when `op == sys::ADD`, `val` is an `ADD` binary operator supporting `get_nuw`.
    let has_nuw = op == sys::ADD && unsafe { sys::get_nuw(val.raw()) } != 0;
    let no_wrap = has_nuw
        || (known_low_zero_mask(base_val.raw(), 4) & c_off) == c_off
        || (op == sys::ADD
            && u32::try_from(u64::from(known_max_u32(base_val.raw(), 5)) + u64::from(c_off))
                .is_ok());
    no_wrap.then_some((base_val, c_off))
}

#[cfg(test)]
mod tests;
