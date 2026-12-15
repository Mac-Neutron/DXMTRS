//! airconv's function passes, which the pass pipeline runs where its text names them.
//!
//! `Lower16BitTexReadPass`, `SimdgroupImplicitMemBarrierPass`, `PromoteSmallAllocaPass`,
//! `LegalizeI1VectorBitcastPass`, and `LowerFastMathIntrinsicsPass` run inside LLVM's pass manager
//! via [`table`] (`LLVMAIRRunPasses`).

use core::{
    cmp::Ordering,
    ffi::{CStr, c_void},
    ptr,
};

use crate::llvm::{FastMath, sys, value_name};

/// The 16-bit read pass's name in the pipeline's text, as LLVM printed the C++ class.
pub const LOWER_16BIT_TEXREAD: &str = "air::Lower16BitTexReadPass";
/// The barrier pass's name in the pipeline's text, as LLVM printed the C++ class.
pub const SIMDGROUP_IMPLICIT_MEMBARRIER: &str = "air::SimdgroupImplicitMemBarrierPass";
/// The small-alloca promotion pass's name in the pipeline's text.
pub const PROMOTE_SMALL_ALLOCA: &str = "air::PromoteSmallAllocaPass";
/// The `i1`-vector bitcast legalization pass's name in the pipeline's text.
pub const LEGALIZE_I1_VECTOR_BITCAST: &str = "air::LegalizeI1VectorBitcastPass";
/// The fast-math intrinsic lowering pass's name in the pipeline's text.
pub const LOWER_FAST_MATH_INTRINSICS: &str = "air::LowerFastMathIntrinsicsPass";

/// `MemFlags::Threadgroup`, the barrier's first argument.
const THREADGROUP_MEM_FLAGS: u64 = 2;
/// The address space of threadgroup memory.
const THREADGROUP_ADDRESS_SPACE: u32 = 3;

/// The registered airconv function passes, as the pipeline's parser is told of them.
#[must_use]
pub fn table() -> [sys::AirFunctionPass; 5] {
    [
        sys::AirFunctionPass {
            name: LOWER_16BIT_TEXREAD.as_ptr().cast(),
            name_len: LOWER_16BIT_TEXREAD.len(),
            run: run_lower_16bit_texread,
            ctx: ptr::null_mut(),
        },
        sys::AirFunctionPass {
            name: SIMDGROUP_IMPLICIT_MEMBARRIER.as_ptr().cast(),
            name_len: SIMDGROUP_IMPLICIT_MEMBARRIER.len(),
            run: run_simdgroup_implicit_membarrier,
            ctx: ptr::null_mut(),
        },
        sys::AirFunctionPass {
            name: PROMOTE_SMALL_ALLOCA.as_ptr().cast(),
            name_len: PROMOTE_SMALL_ALLOCA.len(),
            run: run_promote_small_alloca,
            ctx: ptr::null_mut(),
        },
        sys::AirFunctionPass {
            name: LEGALIZE_I1_VECTOR_BITCAST.as_ptr().cast(),
            name_len: LEGALIZE_I1_VECTOR_BITCAST.len(),
            run: run_legalize_i1_vector_bitcast,
            ctx: ptr::null_mut(),
        },
        sys::AirFunctionPass {
            name: LOWER_FAST_MATH_INTRINSICS.as_ptr().cast(),
            name_len: LOWER_FAST_MATH_INTRINSICS.len(),
            run: run_lower_fast_math_intrinsics,
            ctx: ptr::null_mut(),
        },
    ]
}

extern "C" fn run_lower_16bit_texread(
    _ctx: *mut c_void,
    function: sys::ValueRef,
    _analyses: sys::AirFunctionAnalysesRef,
) -> sys::Bool {
    lower_16bit_texread(function).into()
}

extern "C" fn run_simdgroup_implicit_membarrier(
    _ctx: *mut c_void,
    function: sys::ValueRef,
    analyses: sys::AirFunctionAnalysesRef,
) -> sys::Bool {
    simdgroup_implicit_membarrier(function, analyses).into()
}

extern "C" fn run_promote_small_alloca(
    _ctx: *mut c_void,
    function: sys::ValueRef,
    _analyses: sys::AirFunctionAnalysesRef,
) -> sys::Bool {
    promote_small_alloca(function).into()
}

extern "C" fn run_legalize_i1_vector_bitcast(
    _ctx: *mut c_void,
    function: sys::ValueRef,
    _analyses: sys::AirFunctionAnalysesRef,
) -> sys::Bool {
    legalize_i1_vector_bitcast(function).into()
}

extern "C" fn run_lower_fast_math_intrinsics(
    _ctx: *mut c_void,
    function: sys::ValueRef,
    _analyses: sys::AirFunctionAnalysesRef,
) -> sys::Bool {
    lower_fast_math_intrinsics(function).into()
}

/// The type of `value`, a live value of the function a pass was handed.
fn type_of(value: sys::ValueRef) -> sys::TypeRef {
    // SAFETY: a live value.
    unsafe { sys::type_of(value) }
}

/// Operand `index` of `user`, an instruction that has it.
fn operand(user: sys::ValueRef, index: u32) -> sys::ValueRef {
    // SAFETY: a live instruction with more than `index` operands.
    unsafe { sys::get_operand(user, index) }
}

/// The constant `value` of the integer type `ty`.
fn const_int(ty: sys::TypeRef, value: u64) -> sys::ValueRef {
    // SAFETY: an integer type of a live context.
    unsafe { sys::const_int(ty, value, 0) }
}

/// Calls `visit` on each instruction of `function`, block by block.
///
/// An instruction's successor is read after its visit, as a C++ range-`for` reads it: one that
/// `visit` inserted right behind the visited instruction is visited too.
fn for_each_instruction(function: sys::ValueRef, mut visit: impl FnMut(sys::ValueRef)) {
    // SAFETY: a live function, as its pass manager handed it over.
    let mut block = unsafe { sys::get_first_basic_block(function) };
    while !block.is_null() {
        // SAFETY: a block of the function.
        let mut inst = unsafe { sys::get_first_instruction(block) };
        while !inst.is_null() {
            visit(inst);
            // SAFETY: `visit` erases nothing, so `inst` is still in its block.
            inst = unsafe { sys::get_next_instruction(inst) };
        }
        // SAFETY: as above; no pass here adds or removes a block.
        block = unsafe { sys::get_next_basic_block(block) };
    }
}

/// The users of `value`, in its use list's order.
fn users(value: sys::ValueRef) -> Vec<sys::ValueRef> {
    let mut out = Vec::new();
    // SAFETY: a live value.
    let mut use_ = unsafe { sys::get_first_use(value) };
    while !use_.is_null() {
        // SAFETY: a use of the list being walked, which nothing changes meanwhile.
        out.push(unsafe { sys::get_user(use_) });
        // SAFETY: as above.
        use_ = unsafe { sys::get_next_use(use_) };
    }
    out
}

/// Whether `ty` is a fixed vector of `count` integers `bits` wide.
fn is_int_vector(ty: sys::TypeRef, count: u32, bits: u32) -> bool {
    // SAFETY: a type of a live context.
    if unsafe { sys::get_type_kind(ty) } != sys::VECTOR_TYPE_KIND {
        return false;
    }
    // SAFETY: a fixed vector type, checked above.
    if unsafe { sys::get_vector_size(ty) } != count {
        return false;
    }
    // SAFETY: as above.
    let element = unsafe { sys::get_element_type(ty) };
    // SAFETY: a type of a live context.
    if unsafe { sys::get_type_kind(element) } != sys::INTEGER_TYPE_KIND {
        return false;
    }
    // SAFETY: an integer type, checked above.
    unsafe { sys::get_int_type_width(element) == bits }
}

/// Whether `user` is an `extractelement` at a constant lane.
fn is_constant_lane_extract(user: sys::ValueRef) -> bool {
    // SAFETY: a live user.
    if unsafe { sys::is_a_extract_element_inst(user) }.is_null() {
        return false;
    }
    // SAFETY: a live value, the extract's lane.
    !unsafe { sys::is_a_constant_int(operand(user, 1)) }.is_null()
}

/// `name` followed by `suffix`, as a C string (LLVM's C builders take one).
///
/// A name holding a NUL ends there, which no value of the translator's has.
fn suffixed(name: &[u8], suffix: &[u8]) -> Vec<u8> {
    let mut out = [name, suffix, b"\0"].concat();
    if let Some(nul) = out.iter().position(|&byte| byte == 0) {
        out.truncate(nul + 1);
    }
    out
}

/// The 32-bit lane of `source` that 16-bit lane `lane` lies in, narrowed to that half.
///
/// Built before `extract` and named after it: the lane's extract, shifted right by 16 for an
/// odd `lane` (`<its name>.lshr16`), truncated to `i16_ty` (`<extract's name>.trunc_to_i16`).
fn narrowed_lane(
    builder: sys::BuilderRef,
    i64_ty: sys::TypeRef,
    i16_ty: sys::TypeRef,
    source: sys::ValueRef,
    extract: sys::ValueRef,
    lane: u64,
) -> sys::ValueRef {
    let name = suffixed(&value_name(extract), b".trunc_to_i16");
    // SAFETY: the builder inserts before `extract`, an instruction of the function, and takes
    // its debug location, as `IRBuilder<> B(EE)` does.
    unsafe { sys::position_builder_before(builder, extract) };
    // The lane is an `i64`, as `CreateExtractElement(Value *, uint64_t)` makes it.
    let index = const_int(i64_ty, lane / 2);
    // SAFETY: a positioned builder; a vector of the function and a constant lane inside it; a
    // NUL-terminated name.
    let wide = unsafe { sys::build_extract_element(builder, source, index, c"".as_ptr()) };
    let half = if lane % 2 == 1 {
        let shift = const_int(type_of(wide), 16);
        let name = suffixed(&value_name(wide), b".lshr16");
        // SAFETY: a positioned builder; two values of one integer type; a NUL-terminated name.
        unsafe { sys::build_l_shr(builder, wide, shift, name.as_ptr().cast()) }
    } else {
        wide
    };
    // SAFETY: a positioned builder; an `i32` narrowed to `i16`; a NUL-terminated name.
    unsafe { sys::build_trunc(builder, half, i16_ty, name.as_ptr().cast()) }
}

/// `Lower16BitTexReadPass`: a 16-bit lane read from a `<4 x i32>` seen as `<8 x i16>`.
///
/// Each `extractelement` at a constant lane of a `bitcast <4 x i32> to <8 x i16>` becomes the
/// 32-bit lane's extract, shifted right by 16 for an odd lane and truncated; the extract and,
/// once nothing uses it, the cast are erased. Answers whether the function changed.
fn lower_16bit_texread(function: sys::ValueRef) -> bool {
    let mut changed = false;
    let mut to_erase = Vec::new();
    // SAFETY: the type of a live function.
    let cx = unsafe { sys::get_type_context(type_of(function)) };
    // SAFETY: a live context; the pass's own builder, freed below.
    let builder = unsafe { sys::create_builder_in_context(cx) };
    // SAFETY: a live context.
    let i64_ty = unsafe { sys::int_type_in_context(cx, 64) };
    for_each_instruction(function, |cast| {
        // SAFETY: an instruction of the function.
        if unsafe { sys::is_a_bit_cast_inst(cast) }.is_null() {
            return;
        }
        let dest_ty = type_of(cast);
        let source = operand(cast, 0);
        if !is_int_vector(type_of(source), 4, 32) || !is_int_vector(dest_ty, 8, 16) {
            return;
        }
        // Collected first: the replacements below change the cast's use list.
        let extracts: Vec<_> = users(cast)
            .into_iter()
            .filter(|&user| is_constant_lane_extract(user))
            .collect();
        if extracts.is_empty() {
            return;
        }
        // SAFETY: a vector type's element type.
        let i16_ty = unsafe { sys::get_element_type(dest_ty) };
        for extract in extracts {
            // SAFETY: a constant integer, checked when the extract was collected.
            let lane = unsafe { sys::const_int_get_z_ext_value(operand(extract, 1)) };
            if lane >= 8 {
                continue;
            }
            let narrowed = narrowed_lane(builder, i64_ty, i16_ty, source, extract, lane);
            // SAFETY: two values of one type; `extract` stays in its block until the walk ends.
            unsafe { sys::replace_all_uses_with(extract, narrowed) };
            to_erase.push(extract);
            changed = true;
        }
        to_erase.push(cast);
    });
    for inst in to_erase {
        // SAFETY: an instruction still in the function (each is listed once).
        let unused = unsafe { sys::get_first_use(inst) }.is_null();
        if unused {
            // SAFETY: as above; nothing uses it, tested after the erasures before it.
            unsafe { sys::instruction_erase_from_parent(inst) };
        }
    }
    // SAFETY: the builder made above, freed once.
    unsafe { sys::dispose_builder(builder) };
    changed
}

/// Declares (or finds) `air.simdgroup.barrier` in `module`, a live module.
///
/// `void (i32, i32)`, convergent, nounwind and willreturn, as `AIRBuilder::CreateBarrier`
/// declares it. Answers the function and its type.
#[must_use]
pub fn declare_simdgroup_barrier(module: sys::ModuleRef) -> (sys::ValueRef, sys::TypeRef) {
    const NAME: &CStr = c"air.simdgroup.barrier";
    // SAFETY: a live module.
    let cx = unsafe { sys::get_module_context(module) };
    // SAFETY: a live context.
    let i32_ty = unsafe { sys::int_type_in_context(cx, 32) };
    // SAFETY: as above.
    let void = unsafe { sys::void_type_in_context(cx) };
    let mut params = [i32_ty, i32_ty];
    // SAFETY: types of one context; `params` holds the two parameter types.
    let ty = unsafe { sys::function_type(void, params.as_mut_ptr(), 2, 0) };
    // SAFETY: a live module; a NUL-terminated name.
    let found = unsafe { sys::get_named_function(module, NAME.as_ptr()) };
    if !found.is_null() {
        return (found, ty);
    }
    // SAFETY: as above; `ty` is a function type of the module's context.
    let function = unsafe { sys::add_function(module, NAME.as_ptr(), ty) };
    for name in [&b"convergent"[..], b"nounwind", b"willreturn"] {
        // SAFETY: the name holds its length.
        let kind =
            unsafe { sys::get_enum_attribute_kind_for_name(name.as_ptr().cast(), name.len()) };
        // SAFETY: a live context; `kind` is one of LLVM's enum attributes.
        let attribute = unsafe { sys::create_enum_attribute(cx, kind, 0) };
        // SAFETY: the function made above and an attribute of its context.
        unsafe { sys::add_attribute_at_index(function, sys::ATTRIBUTE_FUNCTION_INDEX, attribute) };
    }
    (function, ty)
}

/// The address space of `inst`'s operand `index`: a load's (0) or a store's (1) pointer.
fn pointer_address_space(inst: sys::ValueRef, index: u32) -> u32 {
    // SAFETY: a pointer type, the type of a load's or a store's pointer operand.
    unsafe { sys::get_pointer_address_space(type_of(operand(inst, index))) }
}

/// Whether `inst` is a store to threadgroup memory.
fn is_threadgroup_store(inst: sys::ValueRef) -> bool {
    // SAFETY: an instruction of the function.
    let is_store = !unsafe { sys::is_a_store_inst(inst) }.is_null();
    is_store && pointer_address_space(inst, 1) == THREADGROUP_ADDRESS_SPACE
}

/// Builds `air.simdgroup.barrier(2, 1)` right after `store`.
///
/// The builder is put at the end of the store's block and then, as a store never ends one,
/// before the instruction after it, whose debug location it takes (`IRBuilder<> builder(BB)`,
/// `SetInsertPoint(next)`).
fn fence(builder: sys::BuilderRef, module: sys::ModuleRef, store: sys::ValueRef) {
    let (barrier, ty) = declare_simdgroup_barrier(module);
    // SAFETY: an instruction in a block.
    let block = unsafe { sys::get_instruction_parent(store) };
    // SAFETY: a builder of the module's context and a block of it.
    unsafe { sys::position_builder_at_end(builder, block) };
    // SAFETY: an instruction in a block.
    let next = unsafe { sys::get_next_instruction(store) };
    if !next.is_null() {
        // SAFETY: as above, and an instruction of that block.
        unsafe { sys::position_builder_before(builder, next) };
    }
    // SAFETY: a live module.
    let cx = unsafe { sys::get_module_context(module) };
    // SAFETY: a live context.
    let i32_ty = unsafe { sys::int_type_in_context(cx, 32) };
    let mut args = [
        const_int(i32_ty, THREADGROUP_MEM_FLAGS),
        const_int(i32_ty, 1),
    ];
    // SAFETY: a positioned builder; `barrier` is of type `ty`, which takes the two `i32`s; a
    // NUL-terminated name.
    unsafe { sys::build_call2(builder, ty, barrier, args.as_mut_ptr(), 2, c"".as_ptr()) };
}

/// `SimdgroupImplicitMemBarrierPass`: a barrier after a threadgroup store a kernel reads back.
///
/// In a module with `!air.kernel`, each load from threadgroup memory whose `MemorySSA`
/// definition is a store to threadgroup memory gets `air.simdgroup.barrier(2, 1)` right after
/// that store, once a store: games expect threadgroup memory to be coherent within a
/// simdgroup, which Metal promises only across a barrier. Only that simplest case is checked,
/// as in DXMT. Answers whether the function changed.
///
/// One case differs from the C++: a load defined by the function's entry (no write before it).
/// DXMT passed that definition's null instruction to `dyn_cast` and crashed; here the load is
/// skipped.
fn simdgroup_implicit_membarrier(
    function: sys::ValueRef,
    analyses: sys::AirFunctionAnalysesRef,
) -> bool {
    const KERNEL: &[u8] = b"air.kernel";
    // SAFETY: a live function.
    let module = unsafe { sys::get_global_parent(function) };
    // SAFETY: a live module; the name holds its length.
    let kernel = unsafe { sys::get_named_metadata(module, KERNEL.as_ptr().cast(), KERNEL.len()) };
    if kernel.is_null() {
        return false;
    }
    let mut loads = Vec::new();
    for_each_instruction(function, |inst| {
        // SAFETY: an instruction of the function.
        let is_load = !unsafe { sys::is_a_load_inst(inst) }.is_null();
        if is_load && pointer_address_space(inst, 0) == THREADGROUP_ADDRESS_SPACE {
            loads.push(inst);
        }
    });
    let mut fenced = Vec::new();
    let mut builder: sys::BuilderRef = ptr::null_mut();
    for load in loads {
        // SAFETY: the analyses of this run and an instruction of `function`. The barriers
        // inserted below leave the analysis as it was computed, as in the C++, which held one
        // `MemorySSA` for the whole pass.
        let store = unsafe { sys::air_get_memory_def_instruction(analyses, function, load) };
        if store.is_null() || fenced.contains(&store) || !is_threadgroup_store(store) {
            continue;
        }
        fenced.push(store);
        if builder.is_null() {
            // SAFETY: a live module.
            let cx = unsafe { sys::get_module_context(module) };
            // SAFETY: a live context; the pass's own builder, freed below.
            builder = unsafe { sys::create_builder_in_context(cx) };
        }
        fence(builder, module, store);
    }
    if !builder.is_null() {
        // SAFETY: the builder made above, freed once.
        unsafe { sys::dispose_builder(builder) };
    }
    !fenced.is_empty()
}

struct AllocaLoad {
    inst: sys::ValueRef,
    const_elem: Option<u32>,
    dyn_idx: Option<sys::ValueRef>,
}

struct AllocaStore {
    inst: sys::ValueRef,
    const_elem: Option<u32>,
    dyn_idx: Option<sys::ValueRef>,
}

struct PromotableAlloca {
    alloca: sys::ValueRef,
    elem_ty: sys::TypeRef,
    elem_bytes: u32,
    count: u32,
    loads: Vec<AllocaLoad>,
    stores: Vec<AllocaStore>,
    geps: Vec<sys::ValueRef>,
    lifetime_calls: Vec<sys::ValueRef>,
}

/// Exact byte size of `ty` for simple scalar and nested-array GEP source types.
fn type_byte_size(ty: sys::TypeRef) -> Option<u64> {
    // SAFETY: `ty` is a live type of the function's context.
    match unsafe { sys::get_type_kind(ty) } {
        sys::HALF_TYPE_KIND => Some(2),
        sys::FLOAT_TYPE_KIND => Some(4),
        // SAFETY: `ty` is an integer type.
        sys::INTEGER_TYPE_KIND => match unsafe { sys::get_int_type_width(ty) } {
            8 => Some(1),
            16 => Some(2),
            32 => Some(4),
            _ => None,
        },
        sys::ARRAY_TYPE_KIND => {
            // SAFETY: `ty` is an array type.
            let len = u64::from(unsafe { sys::get_array_length(ty) });
            // SAFETY: `ty` is an array type.
            let sub = type_byte_size(unsafe { sys::get_element_type(ty) })?;
            len.checked_mul(sub)
        }
        _ => None,
    }
}

/// Whether `ty` is a scalar integer or float of `elem_bits` bits.
fn is_compatible_scalar(ty: sys::TypeRef, elem_bits: u32) -> bool {
    // SAFETY: `ty` is a live type of the function's context.
    match unsafe { sys::get_type_kind(ty) } {
        sys::HALF_TYPE_KIND => elem_bits == 16,
        sys::FLOAT_TYPE_KIND => elem_bits == 32,
        sys::INTEGER_TYPE_KIND => {
            // SAFETY: `ty` is an integer type.
            let width = unsafe { sys::get_int_type_width(ty) };
            width == elem_bits
        }
        _ => false,
    }
}

/// Element metadata `(elem_ty, elem_bits, elem_bytes, count)` if `alloca` is a small array.
fn small_array_alloca_shape(alloca: sys::ValueRef) -> Option<(sys::TypeRef, u32, u32, u32)> {
    // SAFETY: `alloca` is a live `AllocaInst`.
    if unsafe { sys::get_pointer_address_space(type_of(alloca)) } != 0 {
        return None;
    }
    let count_op = operand(alloca, 0);
    // SAFETY: `count_op` is a live operand of `alloca`.
    if unsafe { sys::is_a_constant_int(count_op) }.is_null()
        // SAFETY: `count_op` is a `ConstantInt`.
        || unsafe { sys::const_int_get_z_ext_value(count_op) } != 1
    {
        return None;
    }
    // SAFETY: `alloca` is a live `AllocaInst`.
    let allocated_ty = unsafe { sys::get_allocated_type(alloca) };
    // SAFETY: `allocated_ty` is a live type.
    if unsafe { sys::get_type_kind(allocated_ty) } != sys::ARRAY_TYPE_KIND {
        return None;
    }
    // SAFETY: `allocated_ty` is an array type.
    let count = unsafe { sys::get_array_length(allocated_ty) };
    if !(2..=16).contains(&count) {
        return None;
    }
    // SAFETY: `allocated_ty` is an array type.
    let elem_ty = unsafe { sys::get_element_type(allocated_ty) };
    // SAFETY: `elem_ty` is a live type.
    let (elem_bits, elem_bytes) = match unsafe { sys::get_type_kind(elem_ty) } {
        sys::HALF_TYPE_KIND => (16, 2),
        sys::FLOAT_TYPE_KIND => (32, 4),
        // SAFETY: `elem_ty` is an integer type.
        sys::INTEGER_TYPE_KIND => match unsafe { sys::get_int_type_width(elem_ty) } {
            16 => (16, 2),
            32 => (32, 4),
            _ => return None,
        },
        _ => return None,
    };
    Some((elem_ty, elem_bits, elem_bytes, count))
}

/// Advances `(base_off, base_dyn)` across `gep`'s index operands, or `None` if unsupported.
fn gep_step(
    gep: sys::ValueRef,
    base_off: u64,
    base_dyn: Option<sys::ValueRef>,
    elem_bytes: u64,
) -> Option<(u64, Option<sys::ValueRef>)> {
    // SAFETY: `gep` is a live `GetElementPtrInst`.
    let num_ops = u32::try_from(unsafe { sys::get_num_operands(gep) }).ok()?;
    if num_ops < 2 {
        return None;
    }
    // SAFETY: `gep` is a live `GetElementPtrInst`.
    let mut cur_ty = unsafe { sys::get_gep_source_element_type(gep) };
    let mut const_delta: i128 = 0;
    let mut dyn_idx: Option<sys::ValueRef> = None;
    for op_idx in 1..num_ops {
        if op_idx > 1 {
            // SAFETY: `cur_ty` is a live type.
            if unsafe { sys::get_type_kind(cur_ty) } != sys::ARRAY_TYPE_KIND {
                return None;
            }
            // SAFETY: `cur_ty` is an array type.
            cur_ty = unsafe { sys::get_element_type(cur_ty) };
        }
        let stride = type_byte_size(cur_ty)?;
        let idx_val = operand(gep, op_idx);
        // SAFETY: `idx_val` is a live value.
        if unsafe { sys::is_a_constant_int(idx_val) }.is_null() {
            if base_dyn.is_some() || dyn_idx.is_some() || base_off != 0 || const_delta != 0 {
                return None;
            }
            // SAFETY: `idx_val` is a live value.
            if unsafe { sys::get_type_kind(type_of(idx_val)) } != sys::INTEGER_TYPE_KIND {
                return None;
            }
            if stride != elem_bytes {
                return None;
            }
            dyn_idx = Some(idx_val);
        } else {
            // SAFETY: `idx_val` is a `ConstantInt`.
            let s = i128::from(unsafe { sys::const_int_get_s_ext_value(idx_val) });
            if dyn_idx.is_some() {
                if s != 0 {
                    return None;
                }
            } else {
                const_delta = const_delta.checked_add(s.checked_mul(i128::from(stride))?)?;
            }
        }
    }
    if let Some(d) = dyn_idx {
        return Some((0, Some(d)));
    }
    if base_dyn.is_some() {
        if const_delta != 0 {
            return None;
        }
        return Some((0, base_dyn));
    }
    let total = i128::from(base_off).checked_add(const_delta)?;
    u64::try_from(total).ok().map(|off| (off, None))
}

/// Validates a leaf access location into `(const_elem, dyn_idx)`.
fn leaf_location(
    base_off: u64,
    dyn_idx: Option<sys::ValueRef>,
    elem_bytes: u64,
    count: u32,
) -> Option<(Option<u32>, Option<sys::ValueRef>)> {
    if dyn_idx.is_some() {
        return Some((None, dyn_idx));
    }
    if !base_off.is_multiple_of(elem_bytes) {
        return None;
    }
    let elem = u32::try_from(base_off / elem_bytes).ok()?;
    if elem >= count {
        return None;
    }
    Some((Some(elem), None))
}

/// Analyzes `alloca` and collects all transitive GEP, load, store, and lifetime uses.
fn analyze_promotable_alloca(alloca: sys::ValueRef) -> Option<PromotableAlloca> {
    let (elem_ty, elem_bits, elem_bytes, count) = small_array_alloca_shape(alloca)?;
    let mut loads = Vec::new();
    let mut stores = Vec::new();
    let mut geps = Vec::new();
    let mut lifetime_calls = Vec::new();
    let mut worklist = vec![(alloca, 0_u64, None)];

    while let Some((ptr, base_off, dyn_idx)) = worklist.pop() {
        for user in users(ptr) {
            // SAFETY: `user` is a live instruction.
            if !unsafe { sys::is_a_get_element_ptr_inst(user) }.is_null() {
                if operand(user, 0) != ptr {
                    return None;
                }
                let (next_off, next_dyn) =
                    gep_step(user, base_off, dyn_idx, u64::from(elem_bytes))?;
                geps.push(user);
                worklist.push((user, next_off, next_dyn));
                continue;
            }
            // SAFETY: `user` is a live instruction.
            if !unsafe { sys::is_a_load_inst(user) }.is_null() {
                // SAFETY: `user` is a `LoadInst`.
                if unsafe { sys::get_volatile(user) } != 0
                    // SAFETY: `user` is a `LoadInst`.
                    || unsafe { sys::get_ordering(user) } != sys::ATOMIC_ORDERING_NOT_ATOMIC
                {
                    return None;
                }
                if !is_compatible_scalar(type_of(user), elem_bits) {
                    return None;
                }
                let (const_elem, dyn_idx) =
                    leaf_location(base_off, dyn_idx, u64::from(elem_bytes), count)?;
                loads.push(AllocaLoad {
                    inst: user,
                    const_elem,
                    dyn_idx,
                });
                continue;
            }
            // SAFETY: `user` is a live instruction.
            if !unsafe { sys::is_a_store_inst(user) }.is_null() {
                if operand(user, 1) != ptr || operand(user, 0) == ptr {
                    return None;
                }
                // SAFETY: `user` is a `StoreInst`.
                if unsafe { sys::get_volatile(user) } != 0
                    // SAFETY: `user` is a `StoreInst`.
                    || unsafe { sys::get_ordering(user) } != sys::ATOMIC_ORDERING_NOT_ATOMIC
                {
                    return None;
                }
                if !is_compatible_scalar(type_of(operand(user, 0)), elem_bits) {
                    return None;
                }
                let (const_elem, dyn_idx) =
                    leaf_location(base_off, dyn_idx, u64::from(elem_bytes), count)?;
                stores.push(AllocaStore {
                    inst: user,
                    const_elem,
                    dyn_idx,
                });
                continue;
            }
            // SAFETY: `user` is a live instruction.
            if !unsafe { sys::is_a_call_inst(user) }.is_null() {
                // SAFETY: `user` is a `CallInst`.
                let callee = unsafe { sys::get_called_value(user) };
                // SAFETY: `callee` is null or a live value.
                if callee.is_null() || unsafe { sys::is_a_function(callee) }.is_null() {
                    return None;
                }
                let name = value_name(callee);
                if name.starts_with(b"llvm.lifetime.start")
                    || name.starts_with(b"llvm.lifetime.end")
                {
                    lifetime_calls.push(user);
                    continue;
                }
            }
            return None;
        }
    }

    let dyn_loads = loads.iter().filter(|l| l.dyn_idx.is_some()).count();
    let dyn_stores = stores.iter().filter(|s| s.dyn_idx.is_some()).count();
    if dyn_loads == 0 && dyn_stores == 0 {
        return None;
    }
    if count > 8
        && dyn_loads
            .saturating_add(dyn_stores)
            .saturating_mul(count as usize)
            > 256
    {
        return None;
    }

    Some(PromotableAlloca {
        alloca,
        elem_ty,
        elem_bytes,
        count,
        loads,
        stores,
        geps,
        lifetime_calls,
    })
}

/// Rewrites one promotable small array `alloca` into `count` scalar allocas and select trees.
fn rewrite_promoted_alloca(
    builder: sys::BuilderRef,
    entry_bb: sys::BasicBlockRef,
    mut info: PromotableAlloca,
) {
    // SAFETY: `entry_bb` holds at least `info.alloca`.
    let first_inst = unsafe { sys::get_first_instruction(entry_bb) };
    // SAFETY: `builder` is live and `first_inst` is in `entry_bb`.
    unsafe { sys::position_builder_before(builder, first_inst) };

    let n = info.count as usize;
    let mut slots = Vec::with_capacity(n);
    for _ in 0..n {
        // SAFETY: `builder` is positioned in `entry_bb` and `elem_ty` is a valid scalar type.
        let slot = unsafe { sys::build_alloca(builder, info.elem_ty, c"".as_ptr()) };
        // SAFETY: `slot` is an `AllocaInst` and `elem_bytes` is 2 or 4.
        unsafe { sys::set_alignment(slot, info.elem_bytes) };
        slots.push(slot);
    }

    for i in 0..info.loads.len() {
        let Some(entry) = info.loads.get(i) else {
            break;
        };
        let (load, const_elem, dyn_idx) = (entry.inst, entry.const_elem, entry.dyn_idx);
        // SAFETY: `builder` is live and `load` is a live instruction in a block.
        unsafe { sys::position_builder_before(builder, load) };
        let mut val = if let Some(k) = const_elem {
            let Some(&slot) = slots.get(k as usize) else {
                continue;
            };
            // SAFETY: `slot` is an `AllocaInst` of type `elem_ty`.
            let ld = unsafe { sys::build_load2(builder, info.elem_ty, slot, c"".as_ptr()) };
            // SAFETY: `ld` is a `LoadInst`.
            unsafe { sys::set_alignment(ld, info.elem_bytes) };
            ld
        } else if let Some(idx) = dyn_idx {
            let idx_ty = type_of(idx);
            let Some(&first_slot) = slots.first() else {
                continue;
            };
            // SAFETY: `first_slot` is an `AllocaInst` of type `elem_ty`.
            let mut acc =
                unsafe { sys::build_load2(builder, info.elem_ty, first_slot, c"".as_ptr()) };
            // SAFETY: `acc` is a `LoadInst`.
            unsafe { sys::set_alignment(acc, info.elem_bytes) };
            for (k, &slot) in slots.iter().enumerate().skip(1) {
                let k_val = const_int(idx_ty, k as u64);
                // SAFETY: `idx` and `k_val` have integer type `idx_ty`.
                let cmp =
                    unsafe { sys::build_i_cmp(builder, sys::INT_EQ, idx, k_val, c"".as_ptr()) };
                // SAFETY: `slot` is an `AllocaInst` of type `elem_ty`.
                let loaded = unsafe { sys::build_load2(builder, info.elem_ty, slot, c"".as_ptr()) };
                // SAFETY: `loaded` is a `LoadInst`.
                unsafe { sys::set_alignment(loaded, info.elem_bytes) };
                // SAFETY: `cmp` is `i1` and `loaded`/`acc` have type `elem_ty`.
                acc = unsafe { sys::build_select(builder, cmp, loaded, acc, c"".as_ptr()) };
            }
            acc
        } else {
            continue;
        };
        let load_ty = type_of(load);
        if load_ty != info.elem_ty {
            // SAFETY: `val` and `load_ty` are scalar types of equal bit width.
            val = unsafe { sys::build_bit_cast(builder, val, load_ty, c"".as_ptr()) };
        }
        // SAFETY: `load` and `val` have the same type `load_ty`.
        unsafe { sys::replace_all_uses_with(load, val) };
        if let Some(later_loads) = info.loads.get_mut(i + 1..) {
            for later in later_loads {
                if later.dyn_idx == Some(load) {
                    later.dyn_idx = Some(val);
                }
            }
        }
        for store in &mut info.stores {
            if store.dyn_idx == Some(load) {
                store.dyn_idx = Some(val);
            }
        }
    }

    for store in &info.stores {
        // SAFETY: `builder` is live and `store.inst` is a live instruction in a block.
        unsafe { sys::position_builder_before(builder, store.inst) };
        let mut val = operand(store.inst, 0);
        if type_of(val) != info.elem_ty {
            // SAFETY: `val` and `info.elem_ty` are scalar types of equal bit width.
            val = unsafe { sys::build_bit_cast(builder, val, info.elem_ty, c"".as_ptr()) };
        }
        if let Some(k) = store.const_elem {
            let Some(&slot) = slots.get(k as usize) else {
                continue;
            };
            // SAFETY: `val` has type `elem_ty` and `slot` points to `elem_ty`.
            let st = unsafe { sys::build_store(builder, val, slot) };
            // SAFETY: `st` is a `StoreInst`.
            unsafe { sys::set_alignment(st, info.elem_bytes) };
        } else if let Some(idx) = store.dyn_idx {
            let idx_ty = type_of(idx);
            for (k, &slot) in slots.iter().enumerate() {
                // SAFETY: `slot` is an `AllocaInst` of type `elem_ty`.
                let old = unsafe { sys::build_load2(builder, info.elem_ty, slot, c"".as_ptr()) };
                // SAFETY: `old` is a `LoadInst`.
                unsafe { sys::set_alignment(old, info.elem_bytes) };
                let k_val = const_int(idx_ty, k as u64);
                // SAFETY: `idx` and `k_val` have integer type `idx_ty`.
                let cmp =
                    unsafe { sys::build_i_cmp(builder, sys::INT_EQ, idx, k_val, c"".as_ptr()) };
                // SAFETY: `cmp` is `i1` and `val`/`old` have type `elem_ty`.
                let sel = unsafe { sys::build_select(builder, cmp, val, old, c"".as_ptr()) };
                // SAFETY: `sel` has type `elem_ty` and `slot` points to `elem_ty`.
                let st = unsafe { sys::build_store(builder, sel, slot) };
                // SAFETY: `st` is a `StoreInst`.
                unsafe { sys::set_alignment(st, info.elem_bytes) };
            }
        }
    }

    for call in info.lifetime_calls {
        // SAFETY: `call` is an unused `void` lifetime intrinsic in the function.
        unsafe { sys::instruction_erase_from_parent(call) };
    }
    for load in info.loads {
        // SAFETY: `load.inst`'s uses were replaced above.
        if unsafe { sys::get_first_use(load.inst) }.is_null() {
            // SAFETY: `load.inst` is unused.
            unsafe { sys::instruction_erase_from_parent(load.inst) };
        }
    }
    for store in info.stores {
        // SAFETY: `store.inst` is a `void` `StoreInst` with no uses.
        unsafe { sys::instruction_erase_from_parent(store.inst) };
    }
    for gep in info.geps.into_iter().rev() {
        // SAFETY: `gep` is an instruction of the function.
        if unsafe { sys::get_first_use(gep) }.is_null() {
            // SAFETY: `gep` has no remaining uses.
            unsafe { sys::instruction_erase_from_parent(gep) };
        }
    }
    // SAFETY: `info.alloca` is an instruction of the function.
    if unsafe { sys::get_first_use(info.alloca) }.is_null() {
        // SAFETY: `info.alloca` has no remaining uses.
        unsafe { sys::instruction_erase_from_parent(info.alloca) };
    }
}

/// `PromoteSmallAllocaPass`: splits dynamically-indexed small array allocas into scalar slots.
///
/// Later `SROA` can then promote the scalar slots to SSA registers and selects without stack
/// spills.
fn promote_small_alloca(function: sys::ValueRef) -> bool {
    // SAFETY: `function` is a live function.
    let entry_bb = unsafe { sys::get_entry_basic_block(function) };
    if entry_bb.is_null() {
        return false;
    }
    let mut allocas = Vec::new();
    // SAFETY: `entry_bb` is a live basic block of `function`.
    let mut inst = unsafe { sys::get_first_instruction(entry_bb) };
    while !inst.is_null() {
        // SAFETY: `inst` is a live instruction of `entry_bb`.
        if !unsafe { sys::is_a_alloca_inst(inst) }.is_null() {
            allocas.push(inst);
        }
        // SAFETY: `inst` is a live instruction of `entry_bb`.
        inst = unsafe { sys::get_next_instruction(inst) };
    }
    if allocas.is_empty() {
        return false;
    }
    // SAFETY: the type of a live function.
    let cx = unsafe { sys::get_type_context(type_of(function)) };
    // SAFETY: `cx` is a live context; `builder` is freed before return.
    let builder = unsafe { sys::create_builder_in_context(cx) };
    let mut changed = false;
    for alloca in allocas {
        if let Some(info) = analyze_promotable_alloca(alloca) {
            rewrite_promoted_alloca(builder, entry_bb, info);
            changed = true;
        }
    }
    // SAFETY: `builder` was created above and is disposed once.
    unsafe { sys::dispose_builder(builder) };
    changed
}

/// Shared state while lowering `<k x i1>` bitcast `extractelement` users.
struct LegalizeI1Ctx {
    builder: sys::BuilderRef,
    i64_ty: sys::TypeRef,
    dest_elem: sys::TypeRef,
    k: u32,
}

/// Resizes `val` (an integer value) to match `target_bits` (`target_ty`).
fn resize_int(
    builder: sys::BuilderRef,
    val: sys::ValueRef,
    target_ty: sys::TypeRef,
    target_bits: u32,
) -> sys::ValueRef {
    // SAFETY: `type_of(val)` is a live integer type.
    let val_bits = unsafe { sys::get_int_type_width(type_of(val)) };
    match val_bits.cmp(&target_bits) {
        Ordering::Less => {
            // SAFETY: `builder` is positioned and `target_ty` is wider than `val`'s type.
            unsafe { sys::build_z_ext(builder, val, target_ty, c"".as_ptr()) }
        }
        Ordering::Greater => {
            // SAFETY: `builder` is positioned and `target_ty` is narrower than `val`'s type.
            unsafe { sys::build_trunc(builder, val, target_ty, c"".as_ptr()) }
        }
        Ordering::Equal => val,
    }
}

/// Lowers `extractelement` users of `cast` via `<n x i_w_ty>` bit extractions on `int_vec`.
fn lower_vec_extracts(
    lctx: &LegalizeI1Ctx,
    cast_users: &[sys::ValueRef],
    int_vec: sys::ValueRef,
    i_w_ty: sys::TypeRef,
    w: u32,
) -> bool {
    let mut changed = false;
    let zero_w = const_int(i_w_ty, 0);
    let one_w = const_int(i_w_ty, 1);
    let mut dead_extracts = Vec::new();
    for &user in cast_users {
        // SAFETY: `user` is a live instruction in `cast`'s use list.
        if unsafe { sys::is_a_extract_element_inst(user) }.is_null() {
            continue;
        }
        // SAFETY: `user` is a live `ExtractElementInst`.
        unsafe { sys::position_builder_before(lctx.builder, user) };
        let idx_op = operand(user, 1);
        // SAFETY: `idx_op` is a live value.
        let replacement = if unsafe { sys::is_a_constant_int(idx_op) }.is_null() {
            let idx_ty = type_of(idx_op);
            let w_idx = const_int(idx_ty, u64::from(w));
            // SAFETY: `idx_op` and `w_idx` share integer type `idx_ty`.
            let word_idx = unsafe { sys::build_u_div(lctx.builder, idx_op, w_idx, c"".as_ptr()) };
            // SAFETY: `idx_op` and `w_idx` share integer type `idx_ty`.
            let rem_idx = unsafe { sys::build_u_rem(lctx.builder, idx_op, w_idx, c"".as_ptr()) };
            // SAFETY: `int_vec` is a vector and `word_idx` is an integer.
            let word = unsafe {
                sys::build_extract_element(lctx.builder, int_vec, word_idx, c"".as_ptr())
            };
            let shift_amt = resize_int(lctx.builder, rem_idx, i_w_ty, w);
            // SAFETY: `word` and `shift_amt` share integer type `i_w_ty`.
            let shifted = unsafe { sys::build_l_shr(lctx.builder, word, shift_amt, c"".as_ptr()) };
            // SAFETY: `shifted` and `one_w` share integer type `i_w_ty`.
            let masked = unsafe { sys::build_and(lctx.builder, shifted, one_w, c"".as_ptr()) };
            // SAFETY: `masked` and `zero_w` share integer type `i_w_ty`.
            unsafe { sys::build_i_cmp(lctx.builder, sys::INT_NE, masked, zero_w, c"".as_ptr()) }
        } else {
            // SAFETY: `idx_op` was verified to be a `ConstantInt`.
            let bit = unsafe { sys::const_int_get_z_ext_value(idx_op) };
            if bit >= u64::from(lctx.k) {
                const_int(lctx.dest_elem, 0)
            } else {
                let word_idx = const_int(lctx.i64_ty, bit / u64::from(w));
                // SAFETY: `int_vec` is a vector of `i_w_ty` and `word_idx` is `i64`.
                let word = unsafe {
                    sys::build_extract_element(lctx.builder, int_vec, word_idx, c"".as_ptr())
                };
                let mask = const_int(i_w_ty, 1u64 << (bit % u64::from(w)));
                // SAFETY: `word` and `mask` share integer type `i_w_ty`.
                let masked = unsafe { sys::build_and(lctx.builder, word, mask, c"".as_ptr()) };
                // SAFETY: `masked` and `zero_w` share integer type `i_w_ty`.
                unsafe { sys::build_i_cmp(lctx.builder, sys::INT_NE, masked, zero_w, c"".as_ptr()) }
            }
        };
        // SAFETY: `user` and `replacement` have the same `i1` type.
        unsafe { sys::replace_all_uses_with(user, replacement) };
        dead_extracts.push(user);
        changed = true;
    }
    for extract in dead_extracts {
        // SAFETY: `extract` is unused after `replace_all_uses_with`.
        unsafe { sys::instruction_erase_from_parent(extract) };
    }
    changed
}

/// Lowers `extractelement` users of `cast` via scalar integer bit tests on `int_val` (`k <= 64`).
fn lower_scalar_extracts(
    lctx: &LegalizeI1Ctx,
    cast_users: &[sys::ValueRef],
    int_val: sys::ValueRef,
    i_k_ty: sys::TypeRef,
) -> bool {
    let mut changed = false;
    let zero_k = const_int(i_k_ty, 0);
    let one_k = const_int(i_k_ty, 1);
    let mut dead_extracts = Vec::new();
    for &user in cast_users {
        // SAFETY: `user` is a live instruction in `cast`'s use list.
        if unsafe { sys::is_a_extract_element_inst(user) }.is_null() {
            continue;
        }
        // SAFETY: `user` is a live `ExtractElementInst`.
        unsafe { sys::position_builder_before(lctx.builder, user) };
        let idx_op = operand(user, 1);
        // SAFETY: `idx_op` is a live value.
        let replacement = if unsafe { sys::is_a_constant_int(idx_op) }.is_null() {
            let shift_amt = resize_int(lctx.builder, idx_op, i_k_ty, lctx.k);
            // SAFETY: `int_val` and `shift_amt` share integer type `i_k_ty`.
            let shifted =
                unsafe { sys::build_l_shr(lctx.builder, int_val, shift_amt, c"".as_ptr()) };
            // SAFETY: `shifted` and `one_k` share integer type `i_k_ty`.
            let masked = unsafe { sys::build_and(lctx.builder, shifted, one_k, c"".as_ptr()) };
            // SAFETY: `masked` and `zero_k` share integer type `i_k_ty`.
            unsafe { sys::build_i_cmp(lctx.builder, sys::INT_NE, masked, zero_k, c"".as_ptr()) }
        } else {
            // SAFETY: `idx_op` was verified to be a `ConstantInt`.
            let bit = unsafe { sys::const_int_get_z_ext_value(idx_op) };
            if bit >= u64::from(lctx.k) {
                const_int(lctx.dest_elem, 0)
            } else {
                let mask = const_int(i_k_ty, 1u64 << bit);
                // SAFETY: `int_val` and `mask` share integer type `i_k_ty`.
                let masked = unsafe { sys::build_and(lctx.builder, int_val, mask, c"".as_ptr()) };
                // SAFETY: `masked` and `zero_k` share integer type `i_k_ty`.
                unsafe { sys::build_i_cmp(lctx.builder, sys::INT_NE, masked, zero_k, c"".as_ptr()) }
            }
        };
        // SAFETY: `user` and `replacement` have the same `i1` type.
        unsafe { sys::replace_all_uses_with(user, replacement) };
        dead_extracts.push(user);
        changed = true;
    }
    for extract in dead_extracts {
        // SAFETY: `extract` is unused after `replace_all_uses_with`.
        unsafe { sys::instruction_erase_from_parent(extract) };
    }
    changed
}

/// Peels chained non-pointer `BitCastInst`s from `operand(cast, 0)`, returning `(src, peeled)`.
fn peel_non_pointer_bitcasts(cast: sys::ValueRef) -> (sys::ValueRef, Vec<sys::ValueRef>) {
    let mut src = operand(cast, 0);
    let mut peeled = Vec::new();
    loop {
        // SAFETY: `src` is a live value.
        if unsafe { sys::is_a_bit_cast_inst(src) }.is_null() {
            break;
        }
        let inner = operand(src, 0);
        // SAFETY: `type_of(inner)` is a live type.
        if unsafe { sys::get_type_kind(type_of(inner)) } == sys::POINTER_TYPE_KIND {
            break;
        }
        peeled.push(src);
        src = inner;
    }
    (src, peeled)
}

/// Whether `ty` is a fixed `<k x i1>` vector, returning `(elem_ty, k)` when true.
fn i1_vector_shape(ty: sys::TypeRef) -> Option<(sys::TypeRef, u32)> {
    // SAFETY: `ty` is a live type.
    if unsafe { sys::get_type_kind(ty) } != sys::VECTOR_TYPE_KIND {
        return None;
    }
    // SAFETY: `ty` is a vector type.
    let elem = unsafe { sys::get_element_type(ty) };
    // SAFETY: `elem` is a live type.
    if unsafe { sys::get_type_kind(elem) } != sys::INTEGER_TYPE_KIND {
        return None;
    }
    // SAFETY: `elem` is an integer type.
    if unsafe { sys::get_int_type_width(elem) } != 1 {
        return None;
    }
    // SAFETY: `ty` is a fixed vector type.
    let k = unsafe { sys::get_vector_size(ty) };
    (k > 0).then_some((elem, k))
}

/// `LegalizeI1VectorBitcastPass`: rewrites non-constant-extract bitcasts to `<k x i1>`.
///
/// `AIRBitcodeWriter` only writes `<k x i1>` bitcasts whose source is an integer vector and whose
/// users are in-bounds constant-lane `extractelement`s; scalar, float-vector, and dynamic-lane
/// forms are legalized into integer bitcasts, extracts, shifts, masks, and `icmp ne 0`.
fn legalize_i1_vector_bitcast(function: sys::ValueRef) -> bool {
    let mut casts = Vec::new();
    for_each_instruction(function, |inst| {
        // SAFETY: `inst` is a live instruction of `function`.
        if !unsafe { sys::is_a_bit_cast_inst(inst) }.is_null()
            && i1_vector_shape(type_of(inst)).is_some()
        {
            casts.push(inst);
        }
    });
    if casts.is_empty() {
        return false;
    }
    // SAFETY: `type_of(function)` is a live type.
    let cx = unsafe { sys::get_type_context(type_of(function)) };
    // SAFETY: `cx` is a live context; `builder` is disposed before return.
    let builder = unsafe { sys::create_builder_in_context(cx) };
    // SAFETY: `cx` is a live context.
    let i64_ty = unsafe { sys::int_type_in_context(cx, 64) };
    let mut changed = false;
    let mut dead_casts = Vec::new();

    for cast in casts {
        let dest_ty = type_of(cast);
        let Some((dest_elem, k)) = i1_vector_shape(dest_ty) else {
            continue;
        };
        let (src, peeled) = peel_non_pointer_bitcasts(cast);
        let src_ty = type_of(src);
        // SAFETY: `src_ty` is a live type.
        let src_kind = unsafe { sys::get_type_kind(src_ty) };
        let cast_users = users(cast);
        let lctx = LegalizeI1Ctx {
            builder,
            i64_ty,
            dest_elem,
            k,
        };

        if src_kind == sys::VECTOR_TYPE_KIND {
            // SAFETY: `src_ty` is a vector type.
            let src_elem = unsafe { sys::get_element_type(src_ty) };
            // SAFETY: `src_elem` is a live type.
            let src_elem_kind = unsafe { sys::get_type_kind(src_elem) };
            if src_elem_kind == sys::INTEGER_TYPE_KIND
                && cast_users.iter().all(|&u| {
                    is_constant_lane_extract(u) && {
                        // SAFETY: `is_constant_lane_extract` verified operand 1 is a `ConstantInt`.
                        let lane = unsafe { sys::const_int_get_z_ext_value(operand(u, 1)) };
                        lane < u64::from(k)
                    }
                })
            {
                continue;
            }
            // SAFETY: `src_ty` is a fixed vector type.
            let n = unsafe { sys::get_vector_size(src_ty) };
            if n == 0 || !k.is_multiple_of(n) {
                continue;
            }
            let w = k / n;
            if w == 0 || w > 64 {
                continue;
            }
            // SAFETY: `cast` is a live `BitCastInst`.
            unsafe { sys::position_builder_before(builder, cast) };
            let (i_w_ty, int_vec) = if src_elem_kind == sys::INTEGER_TYPE_KIND {
                (src_elem, src)
            } else {
                // SAFETY: `cx` is a live context and `w` fits `1..=64`.
                let i_w_ty = unsafe { sys::int_type_in_context(cx, w) };
                // SAFETY: `i_w_ty` is a live type and `n > 0`.
                let vec_ty = unsafe { sys::vector_type(i_w_ty, n) };
                // SAFETY: `src` and `vec_ty` have the same total bit width.
                let int_vec = unsafe { sys::build_bit_cast(builder, src, vec_ty, c"".as_ptr()) };
                (i_w_ty, int_vec)
            };
            if lower_vec_extracts(&lctx, &cast_users, int_vec, i_w_ty, w) {
                changed = true;
            }
            // SAFETY: `cast` is a live instruction.
            if !unsafe { sys::get_first_use(cast) }.is_null()
                && src_elem_kind != sys::INTEGER_TYPE_KIND
            {
                // SAFETY: `cast` is a live `BitCastInst`.
                unsafe { sys::position_builder_before(builder, cast) };
                // SAFETY: `int_vec` and `dest_ty` have the same total bit width.
                let replacement =
                    unsafe { sys::build_bit_cast(builder, int_vec, dest_ty, c"".as_ptr()) };
                // SAFETY: `cast` and `replacement` have the same type `dest_ty`.
                unsafe { sys::replace_all_uses_with(cast, replacement) };
                changed = true;
            }
            dead_casts.push(cast);
            dead_casts.extend(peeled);
        } else if matches!(
            src_kind,
            sys::INTEGER_TYPE_KIND
                | sys::HALF_TYPE_KIND
                | sys::FLOAT_TYPE_KIND
                | sys::DOUBLE_TYPE_KIND
        ) {
            // SAFETY: `cast` is a live `BitCastInst`.
            unsafe { sys::position_builder_before(builder, cast) };
            let (i_k_ty, int_val) = if src_kind == sys::INTEGER_TYPE_KIND {
                (src_ty, src)
            } else {
                // SAFETY: `cx` is a live context and `k > 0`.
                let i_k_ty = unsafe { sys::int_type_in_context(cx, k) };
                // SAFETY: `src` and `i_k_ty` have the same total bit width.
                let int_val = unsafe { sys::build_bit_cast(builder, src, i_k_ty, c"".as_ptr()) };
                (i_k_ty, int_val)
            };
            if k <= 64 {
                if lower_scalar_extracts(&lctx, &cast_users, int_val, i_k_ty) {
                    changed = true;
                }
            } else if k.is_multiple_of(32) {
                // SAFETY: `cx` is a live context.
                let i32_ty = unsafe { sys::int_type_in_context(cx, 32) };
                // SAFETY: `i32_ty` is a live type and `k / 32 >= 1`.
                let vec_ty = unsafe { sys::vector_type(i32_ty, k / 32) };
                // SAFETY: `int_val` and `vec_ty` have the same total bit width `k`.
                let int_vec =
                    unsafe { sys::build_bit_cast(builder, int_val, vec_ty, c"".as_ptr()) };
                if lower_vec_extracts(&lctx, &cast_users, int_vec, i32_ty, 32) {
                    changed = true;
                }
            }
            dead_casts.push(cast);
            dead_casts.extend(peeled);
        }
    }

    loop {
        let mut erased_any = false;
        dead_casts.retain(|&inst| {
            // SAFETY: `inst` is a live instruction in the function until erased below.
            if unsafe { sys::get_first_use(inst) }.is_null() {
                // SAFETY: `inst` has no remaining uses.
                unsafe { sys::instruction_erase_from_parent(inst) };
                erased_any = true;
                changed = true;
                false
            } else {
                true
            }
        });
        if !erased_any {
            break;
        }
    }

    // SAFETY: `builder` was created above and is disposed once.
    unsafe { sys::dispose_builder(builder) };
    changed
}

/// Intrinsic name for `air.fast_divide.{f32,v2f32,v3f32,v4f32}`, or `None` for other types.
fn fast_divide_name(ty: sys::TypeRef) -> Option<&'static CStr> {
    // SAFETY: `ty` is a live type in the module's context.
    match unsafe { sys::get_type_kind(ty) } {
        sys::FLOAT_TYPE_KIND => Some(c"air.fast_divide.f32"),
        sys::VECTOR_TYPE_KIND => {
            // SAFETY: `ty` is a vector type.
            let elem = unsafe { sys::get_element_type(ty) };
            // SAFETY: `elem` is a live type in the module's context.
            if unsafe { sys::get_type_kind(elem) } != sys::FLOAT_TYPE_KIND {
                return None;
            }
            // SAFETY: `ty` is a fixed vector type.
            match unsafe { sys::get_vector_size(ty) } {
                2 => Some(c"air.fast_divide.v2f32"),
                3 => Some(c"air.fast_divide.v3f32"),
                4 => Some(c"air.fast_divide.v4f32"),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Intrinsic name for `air.fma.{f32,f16,v2f32,...,v4f16}`, or `None` for other types.
fn fma_name(ty: sys::TypeRef) -> Option<&'static CStr> {
    // SAFETY: `ty` is a live type in the module's context.
    match unsafe { sys::get_type_kind(ty) } {
        sys::FLOAT_TYPE_KIND => Some(c"air.fma.f32"),
        sys::HALF_TYPE_KIND => Some(c"air.fma.f16"),
        sys::VECTOR_TYPE_KIND => {
            // SAFETY: `ty` is a vector type.
            let elem = unsafe { sys::get_element_type(ty) };
            // SAFETY: `elem` is a live type in the module's context.
            let elem_kind = unsafe { sys::get_type_kind(elem) };
            // SAFETY: `ty` is a fixed vector type.
            let size = unsafe { sys::get_vector_size(ty) };
            match (elem_kind, size) {
                (sys::FLOAT_TYPE_KIND, 2) => Some(c"air.fma.v2f32"),
                (sys::FLOAT_TYPE_KIND, 3) => Some(c"air.fma.v3f32"),
                (sys::FLOAT_TYPE_KIND, 4) => Some(c"air.fma.v4f32"),
                (sys::HALF_TYPE_KIND, 2) => Some(c"air.fma.v2f16"),
                (sys::HALF_TYPE_KIND, 3) => Some(c"air.fma.v3f16"),
                (sys::HALF_TYPE_KIND, 4) => Some(c"air.fma.v4f16"),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Declares or finds a pure AIR intrinsic in `module` matching `AirBuilder`'s `PURE` attributes.
fn declare_pure_intrinsic(module: sys::ModuleRef, name: &CStr, ty: sys::TypeRef) -> sys::ValueRef {
    // SAFETY: `module` is live and `name` is NUL-terminated.
    let found = unsafe { sys::get_named_function(module, name.as_ptr()) };
    if !found.is_null() {
        return found;
    }
    // SAFETY: `module` is live.
    let cx = unsafe { sys::get_module_context(module) };
    // SAFETY: `module` is live, `name` is NUL-terminated, and `ty` is a function type of `cx`.
    let function = unsafe { sys::add_function(module, name.as_ptr(), ty) };
    for attr_name in [
        &b"mustprogress"[..],
        b"nofree",
        b"nosync",
        b"nounwind",
        b"willreturn",
    ] {
        // SAFETY: `attr_name` holds its length.
        let kind = unsafe {
            sys::get_enum_attribute_kind_for_name(attr_name.as_ptr().cast(), attr_name.len())
        };
        // SAFETY: `cx` is live and `kind` is an LLVM enum attribute kind.
        let attribute = unsafe { sys::create_enum_attribute(cx, kind, 0) };
        // SAFETY: `function` was created in `cx` and `attribute` belongs to `cx`.
        unsafe { sys::add_attribute_at_index(function, sys::ATTRIBUTE_FUNCTION_INDEX, attribute) };
    }
    // `readnone` maps to `memory(none)` (`MemoryEffects::none()` = 0) in LLVM 23.
    // SAFETY: `"memory"` holds its length.
    let mem_kind = unsafe { sys::get_enum_attribute_kind_for_name(b"memory".as_ptr().cast(), 6) };
    // SAFETY: `cx` is live and `mem_kind` is LLVM's `memory` attribute kind.
    let mem_attr = unsafe { sys::create_enum_attribute(cx, mem_kind, 0) };
    // SAFETY: `function` was created in `cx` and `mem_attr` belongs to `cx`.
    unsafe { sys::add_attribute_at_index(function, sys::ATTRIBUTE_FUNCTION_INDEX, mem_attr) };
    function
}

/// Whether `v` is a single-use `fmul` with `contract` fast-math flag enabled.
fn is_contractable_single_use_fmul(v: sys::ValueRef) -> bool {
    // SAFETY: `v` is a live operand value.
    if unsafe { sys::is_a_instruction(v) }.is_null() {
        return false;
    }
    // SAFETY: `v` is a live instruction.
    if unsafe { sys::get_instruction_opcode(v) } != sys::F_MUL {
        return false;
    }
    // SAFETY: `v` is an `FMul` instruction, which supports fast-math flags.
    if (unsafe { sys::get_fast_math_flags(v) } & FastMath::ALLOW_CONTRACT.bits()) == 0 {
        return false;
    }
    // SAFETY: `v` is a live value.
    let first_use = unsafe { sys::get_first_use(v) };
    // SAFETY: `first_use` is valid when non-null.
    !first_use.is_null() && unsafe { sys::get_next_use(first_use) }.is_null()
}

/// Builds `fneg v` at `builder`'s current position and copies `fmf` if it is an instruction.
fn build_fneg_with_fmf(builder: sys::BuilderRef, v: sys::ValueRef, fmf: u32) -> sys::ValueRef {
    // SAFETY: `builder` is positioned and `v` is a floating-point value of its context.
    let neg = unsafe { sys::build_f_neg(builder, v, c"".as_ptr()) };
    // SAFETY: `neg` is a live value of the module's context.
    if !unsafe { sys::is_a_instruction(neg) }.is_null()
        // SAFETY: `neg` is a live instruction.
        && unsafe { sys::can_value_use_fast_math_flags(neg) } != 0
    {
        // SAFETY: `neg` is an instruction supporting fast-math flags.
        unsafe { sys::air_copy_fast_math_flags(neg, fmf) };
    }
    neg
}

/// `LowerFastMathIntrinsicsPass`: lowers fast `fdiv` and contractable `fmul + fadd`/`fsub`.
///
/// Rewrites fast `fdiv` to `@air.fast_divide.*` and single-use contractable `fmul` + `fadd` or
/// `fsub` trees to `@air.fma.*`. Answers whether the function changed.
fn lower_fast_math_intrinsics(function: sys::ValueRef) -> bool {
    // SAFETY: `function` is a live function.
    let module = unsafe { sys::get_global_parent(function) };
    // SAFETY: `function` is a live value.
    let cx = unsafe { sys::get_type_context(type_of(function)) };
    // SAFETY: `cx` is a live context; `builder` is disposed below.
    let builder = unsafe { sys::create_builder_in_context(cx) };
    let mut changed = false;
    let mut to_erase = Vec::new();

    for_each_instruction(function, |inst| {
        // SAFETY: `inst` is a live instruction.
        let opcode = unsafe { sys::get_instruction_opcode(inst) };
        if !matches!(opcode, sys::F_DIV | sys::F_ADD | sys::F_SUB) {
            return;
        }
        // SAFETY: `inst` is a live instruction.
        if unsafe { sys::can_value_use_fast_math_flags(inst) } == 0 {
            return;
        }
        // SAFETY: `inst` supports fast-math flags.
        let fmf = unsafe { sys::get_fast_math_flags(inst) };
        let ty = type_of(inst);

        if opcode == sys::F_DIV {
            if (fmf & FastMath::ALLOW_RECIPROCAL.bits()) == 0 {
                return;
            }
            let Some(name) = fast_divide_name(ty) else {
                return;
            };
            let mut params = [ty, ty];
            // SAFETY: `ty` is a live type of `cx`; `params` has length 2.
            let fn_ty = unsafe { sys::function_type(ty, params.as_mut_ptr(), 2, 0) };
            let callee = declare_pure_intrinsic(module, name, fn_ty);
            // SAFETY: `builder` is live and `inst` is in a block.
            unsafe { sys::position_builder_before(builder, inst) };
            let mut args = [operand(inst, 0), operand(inst, 1)];
            // SAFETY: `builder` is positioned, `callee` has type `fn_ty`, and `args` has length 2.
            let call = unsafe {
                sys::build_call2(builder, fn_ty, callee, args.as_mut_ptr(), 2, c"".as_ptr())
            };
            // SAFETY: `call` is a floating-point call instruction.
            unsafe { sys::air_copy_fast_math_flags(call, fmf) };
            // SAFETY: `inst` and `call` have identical type `ty`.
            unsafe { sys::replace_all_uses_with(inst, call) };
            to_erase.push(inst);
            changed = true;
            return;
        }

        if (fmf & FastMath::ALLOW_CONTRACT.bits()) == 0 {
            return;
        }
        let Some(name) = fma_name(ty) else {
            return;
        };
        let lhs = operand(inst, 0);
        let rhs = operand(inst, 1);
        let (a, b, c, mul) = if opcode == sys::F_ADD {
            if is_contractable_single_use_fmul(lhs) {
                // SAFETY: `builder` is live and `inst` is in a block.
                unsafe { sys::position_builder_before(builder, inst) };
                (operand(lhs, 0), operand(lhs, 1), rhs, lhs)
            } else if is_contractable_single_use_fmul(rhs) {
                // SAFETY: `builder` is live and `inst` is in a block.
                unsafe { sys::position_builder_before(builder, inst) };
                (operand(rhs, 0), operand(rhs, 1), lhs, rhs)
            } else {
                return;
            }
        } else if is_contractable_single_use_fmul(lhs) {
            // SAFETY: `builder` is live and `inst` is in a block.
            unsafe { sys::position_builder_before(builder, inst) };
            let neg_rhs = build_fneg_with_fmf(builder, rhs, fmf);
            (operand(lhs, 0), operand(lhs, 1), neg_rhs, lhs)
        } else if is_contractable_single_use_fmul(rhs) {
            // SAFETY: `builder` is live and `inst` is in a block.
            unsafe { sys::position_builder_before(builder, inst) };
            let neg_x = build_fneg_with_fmf(builder, operand(rhs, 0), fmf);
            (neg_x, operand(rhs, 1), lhs, rhs)
        } else {
            return;
        };

        let mut params = [ty, ty, ty];
        // SAFETY: `ty` is a live type of `cx`; `params` has length 3.
        let fn_ty = unsafe { sys::function_type(ty, params.as_mut_ptr(), 3, 0) };
        let callee = declare_pure_intrinsic(module, name, fn_ty);
        let mut args = [a, b, c];
        // SAFETY: `builder` is positioned, `callee` has type `fn_ty`, and `args` has length 3.
        let call =
            unsafe { sys::build_call2(builder, fn_ty, callee, args.as_mut_ptr(), 3, c"".as_ptr()) };
        // SAFETY: `call` is a floating-point call instruction.
        unsafe { sys::air_copy_fast_math_flags(call, fmf) };
        // SAFETY: `inst` and `call` have identical type `ty`.
        unsafe { sys::replace_all_uses_with(inst, call) };
        to_erase.push(inst);
        to_erase.push(mul);
        changed = true;
    });

    for inst in to_erase {
        // SAFETY: `inst` is still in `function` until erased below.
        let unused = unsafe { sys::get_first_use(inst) }.is_null();
        if unused {
            // SAFETY: `inst` has no remaining uses.
            unsafe { sys::instruction_erase_from_parent(inst) };
        }
    }

    // SAFETY: `builder` was created above and is disposed once.
    unsafe { sys::dispose_builder(builder) };
    changed
}
