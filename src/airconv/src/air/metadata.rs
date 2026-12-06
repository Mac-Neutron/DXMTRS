//! The module's AIR version and language metadata, and a function's entry in the module.
//!
//! Ported from `setup_metal_version` (`dxbc_converter.cpp:201-232`) and the converters'
//! `getOrInsertNamedMetadata(<stage>)->addOperand(function_metadata)`. Named metadata prints in
//! the order it was made: the converters set the version right after `CreateFunction` and add the
//! function's entry last.

use core::ffi::CStr;

use rustc_hash::FxHashSet;

use super::signature::Entry;
use crate::{
    abi::SM50_SHADER_METAL_320,
    llvm::{Module, sys},
};

/// `setup_metal_version`: the AIR and Metal versions the module is written for.
///
/// AIR 2.7, Metal 3.2 and macOS 15's triple for `SM50_SHADER_METAL_320`; AIR 2.6 and Metal 3.1
/// for any other version, the module's triple kept.
pub fn set_metal_version(m: &Module<'_>, metal_version: u32) {
    let cx = m.cx();
    let i32_ty = cx.tcx().int(32);
    let int = |value| cx.const_int(i32_ty, value, false).as_metadata();
    let metal_320 = metal_version == SM50_SHADER_METAL_320;
    let (air_minor, metal_minor) = if metal_320 { (7, 2) } else { (6, 1) };
    add(
        m,
        c"air.version",
        cx.md_node(&[int(2), int(air_minor), int(0)]),
    );
    let language = [cx.md_string(b"Metal"), int(3), int(metal_minor), int(0)];
    add(m, c"air.language_version", cx.md_node(&language));
    if metal_320 {
        // SAFETY: a live module; a NUL-terminated triple.
        unsafe { sys::set_target(m.raw(), c"air64-apple-macosx15.0.0".as_ptr()) };
    }
}

/// Emits `!air.compile_options = !{!{!"air.compile.denorms_disable"}}` when `m` uses no `double`
///
/// (`f64`), matching D3D12 SM6.x's mandatory FP32 flush-to-zero semantics.
pub fn set_denorms_disable(m: &Module<'_>) {
    let name = b"air.compile_options";
    // SAFETY: a live module; `name` holds its length.
    let existing = unsafe { sys::get_named_metadata(m.raw(), name.as_ptr().cast(), name.len()) };
    if !existing.is_null() || module_uses_double(m) {
        return;
    }
    let cx = m.cx();
    let option = cx.md_node(&[cx.md_string(b"air.compile.denorms_disable")]);
    add(m, c"air.compile_options", option);
}

fn module_uses_double(m: &Module<'_>) -> bool {
    let mut visited = FxHashSet::default();
    // SAFETY: a live module.
    let mut g = unsafe { sys::get_first_global(m.raw()) };
    while !g.is_null() {
        // SAFETY: a global of `m`.
        let ty = unsafe { sys::global_get_value_type(g) };
        if type_uses_double(ty, &mut visited) {
            return true;
        }
        // SAFETY: a global of `m`.
        g = unsafe { sys::get_next_global(g) };
    }
    // SAFETY: a live module.
    let mut f = unsafe { sys::get_first_function(m.raw()) };
    while !f.is_null() {
        // SAFETY: a function of `m`.
        let fn_ty = unsafe { sys::global_get_value_type(f) };
        if type_uses_double(fn_ty, &mut visited) {
            return true;
        }
        // SAFETY: a function of `m`.
        let mut bb = unsafe { sys::get_first_basic_block(f) };
        while !bb.is_null() {
            // SAFETY: a block of `f`.
            let mut inst = unsafe { sys::get_first_instruction(bb) };
            while !inst.is_null() {
                // SAFETY: an instruction of `bb`.
                if type_uses_double(unsafe { sys::type_of(inst) }, &mut visited) {
                    return true;
                }
                // SAFETY: an instruction of `bb`.
                let n = unsafe { sys::get_num_operands(inst) };
                for i in 0..u32::try_from(n).unwrap_or(0) {
                    // SAFETY: `i < n`.
                    let op = unsafe { sys::get_operand(inst, i) };
                    // SAFETY: operand of `inst`.
                    if !op.is_null() && type_uses_double(unsafe { sys::type_of(op) }, &mut visited)
                    {
                        return true;
                    }
                }
                // SAFETY: an instruction of `bb`.
                inst = unsafe { sys::get_next_instruction(inst) };
            }
            // SAFETY: a block of `f`.
            bb = unsafe { sys::get_next_basic_block(bb) };
        }
        // SAFETY: a function of `m`.
        f = unsafe { sys::get_next_function(f) };
    }
    false
}

fn type_uses_double(ty: sys::TypeRef, visited: &mut FxHashSet<sys::TypeRef>) -> bool {
    if ty.is_null() || !visited.insert(ty) {
        return false;
    }
    // SAFETY: a valid type of this module's context.
    match unsafe { sys::get_type_kind(ty) } {
        sys::DOUBLE_TYPE_KIND => true,
        sys::VECTOR_TYPE_KIND | sys::ARRAY_TYPE_KIND => {
            // SAFETY: a vector or array type has an element type.
            type_uses_double(unsafe { sys::get_element_type(ty) }, visited)
        }
        sys::STRUCT_TYPE_KIND => {
            // SAFETY: a struct type.
            if unsafe { sys::is_opaque_struct(ty) } != 0 {
                return false;
            }
            // SAFETY: a sized struct type.
            let count = unsafe { sys::count_struct_element_types(ty) };
            let mut fields = vec![core::ptr::null_mut(); count as usize];
            // SAFETY: `fields` holds `count` slots.
            unsafe { sys::get_struct_element_types(ty, fields.as_mut_ptr()) };
            fields.into_iter().any(|f| type_uses_double(f, visited))
        }
        sys::FUNCTION_TYPE_KIND => {
            // SAFETY: a function type.
            if type_uses_double(unsafe { sys::get_return_type(ty) }, visited) {
                return true;
            }
            // SAFETY: a function type.
            let count = unsafe { sys::count_param_types(ty) };
            let mut params = vec![core::ptr::null_mut(); count as usize];
            // SAFETY: `params` holds `count` slots.
            unsafe { sys::get_param_types(ty, params.as_mut_ptr()) };
            params.into_iter().any(|p| type_uses_double(p, visited))
        }
        _ => false,
    }
}

/// Adds a function's entry to its stage's list.
///
/// The list is `air.vertex`, `air.fragment`, `air.kernel`, `air.object` or `air.mesh`.
pub fn add_entry<'cx>(m: &Module<'cx>, stage: &CStr, entry: Entry<'cx>) {
    add(m, stage, entry.node());
}

/// `getOrInsertNamedMetadata(name)->addOperand(node)`, `node` metadata of the module's context.
fn add(m: &Module<'_>, name: &CStr, node: sys::MetadataRef) {
    let cx = m.cx();
    // SAFETY: the context is live and `node` its metadata.
    let value = unsafe { sys::metadata_as_value(cx.raw(), node) };
    // SAFETY: a live module; a NUL-terminated name; `value` wraps a metadata node.
    unsafe { sys::add_named_metadata_operand(m.raw(), name.as_ptr(), value) };
}
