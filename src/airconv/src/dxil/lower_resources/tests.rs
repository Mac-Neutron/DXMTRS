use airconv_ir::shader_info::{Declarations, ShaderInfo};

use super::*;
use crate::{
    abi::SM50_SHADER_METAL_320,
    air::{
        builder::{AirBuilder, SampleType, TextureKind},
        ty::AirTypes,
    },
    dxbc::{
        converter::{
            BindingMap, BufferDescriptor, ConstantBufferDescriptor, Converter, CounterDescriptor,
            SamplerDescriptor, TextureDescriptor,
        },
        resources::Resources,
    },
    dxil::{
        initialize::DxilShader,
        lower::LowerCaches,
        signature::Io,
        types::{EntryInfo, Resource, ResourceFlags, component_type},
    },
    llvm::{Builder, Context, Func, Ty},
    module,
};

#[derive(Default)]
struct StubBindings<'cx> {
    cbuf: Option<Val<'cx>>,
    buf: Option<Val<'cx>>,
    buf_meta: Option<Val<'cx>>,
    global_coherent: bool,
    uav_tex: Option<(Val<'cx>, Val<'cx>, Kind, SampleType)>,
}

impl<'cx> BindingMap<'cx> for StubBindings<'cx> {
    fn constant_buffer(
        &self,
        _air: &AirBuilder<'_, 'cx>,
        _function: Func<'cx>,
        _range: u32,
        _index: Val<'cx>,
    ) -> Result<Option<ConstantBufferDescriptor<'cx>>, Error> {
        Ok(self
            .cbuf
            .map(|pointer| ConstantBufferDescriptor { pointer }))
    }

    fn sampler(
        &self,
        _air: &AirBuilder<'_, 'cx>,
        _function: Func<'cx>,
        _range: u32,
        _index: Val<'cx>,
    ) -> Result<Option<SamplerDescriptor<'cx>>, Error> {
        Ok(None)
    }

    fn srv_texture(
        &self,
        _air: &AirBuilder<'_, 'cx>,
        _function: Func<'cx>,
        _range: u32,
        _index: Val<'cx>,
    ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
        Ok(None)
    }

    fn uav_texture(
        &self,
        _air: &AirBuilder<'_, 'cx>,
        _function: Func<'cx>,
        _range: u32,
        _index: Val<'cx>,
    ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
        Ok(self
            .uav_tex
            .as_ref()
            .map(
                |&(handle, metadata, kind, ref sample_type)| TextureDescriptor {
                    handle,
                    metadata,
                    global_coherent: false,
                    kind,
                    kind_logical: kind,
                    memory_access: MemoryAccess::Write,
                    sample_type: match *sample_type {
                        SampleType::Float => SampleType::Float,
                        SampleType::Int => SampleType::Int,
                        SampleType::Uint => SampleType::Uint,
                    },
                    buffer_address: None,
                },
            ))
    }

    fn srv_buffer(
        &self,
        _air: &AirBuilder<'_, 'cx>,
        _function: Func<'cx>,
        _range: u32,
        _index: Val<'cx>,
    ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
        Ok(self.buf.map(|pointer| BufferDescriptor {
            pointer,
            metadata: self.buf_meta,
            structure_stride: 0,
            global_coherent: self.global_coherent,
        }))
    }

    fn uav_buffer(
        &self,
        air: &AirBuilder<'_, 'cx>,
        function: Func<'cx>,
        range: u32,
        index: Val<'cx>,
    ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
        self.srv_buffer(air, function, range, index)
    }

    fn uav_counter(
        &self,
        _air: &AirBuilder<'_, 'cx>,
        _function: Func<'cx>,
        _range: u32,
        _index: Val<'cx>,
    ) -> Result<Option<CounterDescriptor<'cx>>, Error> {
        Ok(None)
    }
}

fn ok<T>(result: Result<T, Error>) -> T {
    result.unwrap_or_else(|e| panic!("{}", String::from_utf8_lossy(e.text())))
}

fn make_entry() -> EntryInfo {
    EntryInfo {
        kind: shader_kind::COMPUTE,
        resources: vec![
            Resource {
                id: 0,
                cls: resource_class::CBUFFER,
                kind: resource_kind::CBUFFER,
                space: 0,
                lower_bound: 0,
                size: 1,
                element_type: 0,
                stride: 0,
                cbuffer_size: 256,
                flags: ResourceFlags::NONE,
                heap_props: [0; 2],
            },
            Resource {
                id: 0,
                cls: resource_class::UAV,
                kind: resource_kind::TYPED_BUFFER,
                space: 0,
                lower_bound: 0,
                size: 1,
                element_type: component_type::F32,
                stride: 0,
                cbuffer_size: 0,
                flags: ResourceFlags::NONE,
                heap_props: [0; 2],
            },
        ],
        ..EntryInfo::default()
    }
}

fn make_shader(entry: EntryInfo) -> DxilShader {
    DxilShader {
        program_type: 5,
        info: ShaderInfo::default(),
        decls: Declarations::default(),
        io: Io::default(),
        bitcode: Vec::new(),
        entry,
        lane_index_arg: 0,
        lane_count_arg: 1,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: false,
        writes_buffer_uav: false,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 0,
        ps_row_effect_deps: 0,
    }
}

fn declare_dx_op<'cx>(
    m: &crate::llvm::Module<'cx>,
    name: &[u8],
    ret: Ty,
    params: &[Ty],
) -> Func<'cx> {
    let fn_ty = m.cx().tcx().function(ret, params, false);
    ok(m.get_or_insert_function(name, fn_ty, &[]))
}

#[test]
fn typed_buffer_store_emits_oob_guard() {
    let cx = Context::new();
    let m = module::initialize(&cx, c"tbuf_store.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let float_ty = tcx.float();
    let cbuf_ptr_ty = tcx.ptr(tcx.array(types.int4, 16), 2);
    let tex_ty = tcx.ptr(tcx.named_struct(c"struct._texture_buffer_1d_t"), 1);

    let fn_ty = tcx.function(
        tcx.void(),
        &[cbuf_ptr_ty, tex_ty, long_ty, int_ty, float_ty],
        false,
    );
    let function = ok(m.add_function(b"main", fn_ty));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);
    assert_eq!(air.texture_handle_type(TextureKind::TextureBuffer), tex_ty);

    let bindings = StubBindings {
        cbuf: Some(function.param(tcx, 0).unwrap()),
        uav_tex: Some((
            function.param(tcx, 1).unwrap(),
            function.param(tcx, 2).unwrap(),
            Kind::TextureBuffer,
            SampleType::Float,
        )),
        ..StubBindings::default()
    };
    let dyn_idx = function.param(tcx, 3).unwrap();
    let valf = function.param(tcx, 4).unwrap();

    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let handle = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::UAV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );
    let store_fn = declare_dx_op(
        &m,
        b"dx.op.bufferStore.f32",
        tcx.void(),
        &[
            int_ty, handle_ty, int_ty, int_ty, float_ty, float_ty, float_ty, float_ty, byte_ty,
        ],
    );
    let store_call = b.call(
        store_fn,
        &[
            cx.const_int(int_ty, u64::from(op::BUFFER_STORE), false),
            handle,
            dyn_idx,
            cx.undef(int_ty),
            valf,
            valf,
            valf,
            valf,
            cx.const_int(byte_ty, 0xf, false),
        ],
    );
    b.ret_void();

    let entry = make_entry();
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    // SAFETY: `store_call` is live in `function` and is not reused after `lower`.
    ok(unsafe { lowering.lower(store_call) });

    let text = String::from_utf8(m.print()).unwrap();
    assert!(text.contains("icmp uge i32 "), "{text}");
    assert!(text.contains("select i1 "), "{text}");
    assert!(text.contains(", i32 -1,"), "{text}");
    assert!(text.contains("air.write_texture_buffer_1d"), "{text}");
}

#[test]
fn cbuffer_load_uses_byte_gep_and_aligned_load() {
    let cx = Context::new();
    let m = module::initialize(&cx, c"cbufload.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let short_ty = tcx.int(16);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let float_ty = tcx.float();
    let double_ty = tcx.double();
    let cbuf_ptr_ty = tcx.ptr(tcx.array(types.int4, 16), 2);
    let tex_ty = tcx.ptr(tcx.named_struct(c"struct._texture_buffer_1d_t"), 1);

    let fn_ty = tcx.function(tcx.void(), &[cbuf_ptr_ty, tex_ty, long_ty, int_ty], false);
    let function = ok(m.add_function(b"main", fn_ty));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);

    let bindings = StubBindings {
        cbuf: Some(function.param(tcx, 0).unwrap()),
        uav_tex: Some((
            function.param(tcx, 1).unwrap(),
            function.param(tcx, 2).unwrap(),
            Kind::TextureBuffer,
            SampleType::Float,
        )),
        ..StubBindings::default()
    };
    let dyn_offset = function.param(tcx, 3).unwrap();

    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let handle = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::CBUFFER), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );

    let make_load = |name, ty, align: u64| {
        let callee = declare_dx_op(&m, name, ty, &[int_ty, handle_ty, int_ty, int_ty]);
        b.call(
            callee,
            &[
                cx.const_int(int_ty, u64::from(op::C_BUFFER_LOAD), false),
                handle,
                dyn_offset,
                cx.const_int(int_ty, align, false),
            ],
        )
    };
    let load_short = make_load(b"dx.op.cbufferLoad.i16", short_ty, 1);
    let load_float = make_load(b"dx.op.cbufferLoad.f32", float_ty, 16);
    let load_long = make_load(b"dx.op.cbufferLoad.i64", long_ty, 4);
    let load_double = make_load(b"dx.op.cbufferLoad.f64", double_ty, 0);

    let callee_bad = declare_dx_op(
        &m,
        b"dx.op.cbufferLoad.i32",
        int_ty,
        &[int_ty, handle_ty, int_ty, int_ty],
    );
    let non_const_align = b.call(
        callee_bad,
        &[
            cx.const_int(int_ty, u64::from(op::C_BUFFER_LOAD), false),
            handle,
            dyn_offset,
            dyn_offset,
        ],
    );
    let non_pow2_align = b.call(
        callee_bad,
        &[
            cx.const_int(int_ty, u64::from(op::C_BUFFER_LOAD), false),
            handle,
            dyn_offset,
            cx.const_int(int_ty, 3, false),
        ],
    );
    b.ret_void();

    let entry = make_entry();
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for call in [load_short, load_float, load_long, load_double] {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    // SAFETY: `non_const_align` is live in `function` and is not reused after `lower`.
    let Err(err) = (unsafe { lowering.lower(non_const_align) }) else {
        panic!("non-constant cbufferLoad alignment succeeded");
    };
    assert_eq!(err.text(), b"dxil: non-constant cbufferLoad alignment");
    // SAFETY: `non_pow2_align` is live in `function` and is not reused after `lower`.
    let Err(err) = (unsafe { lowering.lower(non_pow2_align) }) else {
        panic!("non-power-of-two cbufferLoad alignment succeeded");
    };
    assert_eq!(err.text(), b"dxil: invalid cbufferLoad alignment");

    let text = String::from_utf8(m.print()).unwrap();
    assert!(
        text.contains("getelementptr i8, ptr addrspace(2)"),
        "{text}"
    );
    let has_load = |ty, align| {
        let prefix = format!("load {ty}, ptr addrspace(2) ");
        let suffix = format!(", align {align}, !invariant.load");
        text.lines()
            .any(|line| line.contains(&prefix) && line.contains(&suffix))
    };
    assert!(has_load("i16", 1), "{text}");
    assert!(has_load("float", 16), "{text}");
    assert!(has_load("i64", 4), "{text}");
    assert!(has_load("double", 1), "{text}");
}

fn lower_raw_buffer_case(
    is_store: bool,
    root_desc: bool,
    global_coherent: bool,
    mask: u64,
    align: u64,
) -> String {
    let cx = Context::new();
    let m = module::initialize(&cx, c"rawbuf.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let float_ty = tcx.float();
    let buf_ptr_ty = tcx.ptr(float_ty, 1);
    let resret_f32 = tcx.literal_struct(&[float_ty, float_ty, float_ty, float_ty, int_ty], false);

    let fn_ty = tcx.function(tcx.void(), &[buf_ptr_ty, long_ty, int_ty, float_ty], false);
    let function = ok(m.add_function(b"main", fn_ty));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);

    let meta = if root_desc {
        Some(cx.const_int(long_ty, 0xffff_ffff, false))
    } else {
        Some(function.param(tcx, 1).unwrap())
    };
    let bindings = StubBindings {
        buf: Some(function.param(tcx, 0).unwrap()),
        buf_meta: meta,
        global_coherent,
        ..StubBindings::default()
    };
    let dyn_offset = function.param(tcx, 2).unwrap();
    let valf = function.param(tcx, 3).unwrap();

    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let cls = if is_store {
        resource_class::UAV
    } else {
        resource_class::SRV
    };
    let handle = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(cls), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );
    let call = if is_store {
        let callee = declare_dx_op(
            &m,
            b"dx.op.rawBufferStore.f32",
            tcx.void(),
            &[
                int_ty, handle_ty, int_ty, int_ty, float_ty, float_ty, float_ty, float_ty, byte_ty,
                int_ty,
            ],
        );
        b.call(
            callee,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_STORE), false),
                handle,
                dyn_offset,
                cx.undef(int_ty),
                valf,
                valf,
                valf,
                valf,
                cx.const_int(byte_ty, mask, false),
                cx.const_int(int_ty, align, false),
            ],
        )
    } else {
        let callee = declare_dx_op(
            &m,
            b"dx.op.rawBufferLoad.f32",
            resret_f32,
            &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
        );
        b.call(
            callee,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                handle,
                dyn_offset,
                cx.undef(int_ty),
                cx.const_int(byte_ty, mask, false),
                cx.const_int(int_ty, align, false),
            ],
        )
    };
    b.ret_void();

    let entry = EntryInfo {
        kind: shader_kind::COMPUTE,
        resources: vec![Resource {
            id: 0,
            cls,
            kind: resource_kind::RAW_BUFFER,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: 0,
            stride: 0,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        }],
        ..EntryInfo::default()
    };
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    // SAFETY: `call` is live in `function` and is not reused after `lower`.
    ok(unsafe { lowering.lower(call) });
    String::from_utf8(m.print()).unwrap()
}

#[test]
fn raw_buffer_load_and_store_lowering() {
    struct Case {
        name: &'static str,
        is_store: bool,
        root_desc: bool,
        global_coherent: bool,
        mask: u64,
        align: u64,
        expected_icmp_ule: Option<usize>,
        expected_op: Option<(&'static str, usize)>,
        expected_align: Option<u32>,
        forbidden: &'static [&'static str],
    }

    let cases = [
        Case {
            name: "root_desc_load",
            is_store: false,
            root_desc: true,
            global_coherent: false,
            mask: 0xf,
            align: 4,
            expected_icmp_ule: None,
            expected_op: None,
            expected_align: None,
            forbidden: &["icmp", "select"],
        },
        Case {
            name: "root_desc_store",
            is_store: true,
            root_desc: true,
            global_coherent: false,
            mask: 0xf,
            align: 4,
            expected_icmp_ule: None,
            expected_op: None,
            expected_align: None,
            forbidden: &["icmp", "select"],
        },
        Case {
            name: "store_vec4",
            is_store: true,
            root_desc: false,
            global_coherent: false,
            mask: 0xf,
            align: 4,
            expected_icmp_ule: Some(1),
            expected_op: Some(("store <4 x float>", 1)),
            expected_align: Some(4),
            forbidden: &[],
        },
        Case {
            name: "store_vec3",
            is_store: true,
            root_desc: false,
            global_coherent: false,
            mask: 0b0111,
            align: 4,
            expected_icmp_ule: Some(1),
            expected_op: Some(("store <3 x float>", 1)),
            expected_align: Some(4),
            forbidden: &["<4 x float>"],
        },
        Case {
            name: "store_vec3_align_2",
            is_store: true,
            root_desc: false,
            global_coherent: false,
            mask: 0b0111,
            align: 2,
            expected_icmp_ule: Some(1),
            expected_op: Some(("store float", 3)),
            expected_align: Some(2),
            forbidden: &["<3 x float>"],
        },
        Case {
            name: "store_vec2",
            is_store: true,
            root_desc: false,
            global_coherent: false,
            mask: 0x3,
            align: 4,
            expected_icmp_ule: Some(1),
            expected_op: Some(("store <2 x float>", 1)),
            expected_align: Some(4),
            forbidden: &[],
        },
        Case {
            name: "store_non_contig",
            is_store: true,
            root_desc: false,
            global_coherent: false,
            mask: 0b1010,
            align: 4,
            expected_icmp_ule: Some(1),
            expected_op: Some(("store float", 2)),
            expected_align: None,
            forbidden: &[],
        },
        Case {
            name: "store_coherent",
            is_store: true,
            root_desc: false,
            global_coherent: true,
            mask: 0xf,
            align: 4,
            expected_icmp_ule: Some(1),
            expected_op: Some(("call void @air.store.device_coherent", 4)),
            expected_align: None,
            forbidden: &[],
        },
        Case {
            name: "load_vec4",
            is_store: false,
            root_desc: false,
            global_coherent: false,
            mask: 0xf,
            align: 4,
            expected_icmp_ule: Some(1),
            expected_op: Some(("load <4 x float>", 1)),
            expected_align: Some(4),
            forbidden: &[],
        },
        Case {
            name: "load_vec3",
            is_store: false,
            root_desc: false,
            global_coherent: false,
            mask: 0b0111,
            align: 4,
            expected_icmp_ule: Some(1),
            expected_op: Some(("load <3 x float>", 1)),
            expected_align: Some(4),
            forbidden: &["<4 x float>"],
        },
        Case {
            name: "load_vec3_align_2",
            is_store: false,
            root_desc: false,
            global_coherent: false,
            mask: 0b0111,
            align: 2,
            expected_icmp_ule: Some(1),
            expected_op: Some(("load float, ptr addrspace(1)", 3)),
            expected_align: Some(2),
            forbidden: &["<3 x float>"],
        },
        Case {
            name: "load_packed_align_2",
            is_store: false,
            root_desc: false,
            global_coherent: false,
            mask: 0x1,
            align: 2,
            expected_icmp_ule: Some(1),
            expected_op: Some(("load float, ptr addrspace(1)", 1)),
            expected_align: Some(2),
            forbidden: &[],
        },
        Case {
            name: "store_packed_align_2",
            is_store: true,
            root_desc: false,
            global_coherent: false,
            mask: 0x1,
            align: 2,
            expected_icmp_ule: Some(1),
            expected_op: Some(("store float", 1)),
            expected_align: Some(2),
            forbidden: &[],
        },
        Case {
            name: "load_clamp_excessive_align",
            is_store: false,
            root_desc: true,
            global_coherent: false,
            mask: 0b1111,
            align: 1 << 30,
            expected_icmp_ule: None,
            expected_op: Some(("load float, ptr addrspace(1)", 4)),
            expected_align: Some(1),
            forbidden: &["align 1073741824", "<4 x float>"],
        },
        Case {
            name: "store_clamp_excessive_align",
            is_store: true,
            root_desc: true,
            global_coherent: false,
            mask: 0b1111,
            align: 1 << 30,
            expected_icmp_ule: None,
            expected_op: Some(("store float", 4)),
            expected_align: Some(1),
            forbidden: &["align 1073741824", "<4 x float>"],
        },
    ];

    for case in cases {
        let name = case.name;
        let ir = lower_raw_buffer_case(
            case.is_store,
            case.root_desc,
            case.global_coherent,
            case.mask,
            case.align,
        );
        if let Some(icmp_count) = case.expected_icmp_ule {
            assert_eq!(ir.matches("icmp ule").count(), icmp_count, "{name}:\n{ir}");
        }
        if let Some((op_pat, op_count)) = case.expected_op {
            assert_eq!(ir.matches(op_pat).count(), op_count, "{name}:\n{ir}");
            if let Some(align) = case.expected_align {
                let suffix = format!(", align {align}");
                let inv_prefix = format!("{suffix}, !invariant.load ");
                let srv_load = !case.is_store && !case.global_coherent;
                assert_eq!(
                    ir.lines()
                        .filter(|l| {
                            l.contains(op_pat)
                                && if srv_load && crate::module::wave3_opt_enabled() {
                                    l.contains(&inv_prefix)
                                } else {
                                    l.ends_with(&suffix)
                                }
                        })
                        .count(),
                    op_count,
                    "{name}:\n{ir}"
                );
            }
        }
        if case.mask == 0b0111 {
            assert!(
                ir.contains("icmp uge i32 ") && ir.contains(", 12"),
                "{name}:\n{ir}"
            );
        }
        for bad in case.forbidden {
            assert!(
                !ir.contains(bad),
                "{name} unexpectedly contained {bad}:\n{ir}"
            );
        }
    }
}

fn compile_rw_uav_cs(mode: &str) -> String {
    use airconv_ir::{
        container::{self, fourcc},
        metallib,
    };

    use crate::{
        abi::{ArgChain, SM50_SHADER_ROOT_SIGNATURE, Sm50ShaderRootSignatureData},
        dxil::{converter::convert, signature::Io},
        llvm::Module,
        writer,
    };

    let build_bc = |build: &dyn Fn(&Context, &Module<'_>)| -> Vec<u8> {
        let cx = Context::new();
        let m = Module::new(&cx, c"rw_uav");
        build(&cx, &m);
        let ml = ok(writer::write(&m, &[]));
        metallib::parse(&ml).unwrap().0
    };
    let cs_bc = build_bc(&|cx, m| {
        let tcx = cx.tcx();
        let (i1_ty, i8_ty, i32_ty, f32_ty) = (tcx.int(1), tcx.int(8), tcx.int(32), tcx.float());
        let handle_ty = tcx.ptr(i8_ty, 0);
        let resret_f32 = tcx.literal_struct(&[f32_ty, f32_ty, f32_ty, f32_ty, i32_ty], false);
        let c1 = |v: bool| cx.const_int(i1_ty, u64::from(v), false);
        let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
        let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);

        let create_handle = declare_dx_op(
            m,
            b"dx.op.createHandle",
            handle_ty,
            &[i32_ty, i8_ty, i32_ty, i32_ty, i1_ty],
        );
        let tex_load = declare_dx_op(
            m,
            b"dx.op.textureLoad.f32",
            resret_f32,
            &[
                i32_ty, handle_ty, i32_ty, i32_ty, i32_ty, i32_ty, i32_ty, i32_ty, i32_ty,
            ],
        );
        let tex_store = declare_dx_op(
            m,
            b"dx.op.textureStore.f32",
            tcx.void(),
            &[
                i32_ty, handle_ty, i32_ty, i32_ty, i32_ty, f32_ty, f32_ty, f32_ty, f32_ty, i8_ty,
            ],
        );
        let cs_fn = ok(m.add_function(b"csmain", tcx.function(tcx.void(), &[], false)));
        let b = Builder::new(cx);

        let emit_load = |h, x| {
            let ret = b.call(
                tex_load,
                &[
                    c32(op::TEXTURE_LOAD),
                    h,
                    c32(0),
                    x,
                    c32(0),
                    cx.undef(i32_ty),
                    c32(0),
                    c32(0),
                    cx.undef(i32_ty),
                ],
            );
            b.extract_value(ret, 0)
        };
        let emit_store = |h, x, v| {
            let _ = b.call(
                tex_store,
                &[
                    c32(op::TEXTURE_STORE),
                    h,
                    x,
                    c32(0),
                    cx.undef(i32_ty),
                    v,
                    v,
                    v,
                    v,
                    c8(0xf),
                ],
            );
        };

        let entry_bb = cs_fn.append_block(cx, c"entry").unwrap();
        b.position_at_end(entry_bb);
        let handle = b.call(
            create_handle,
            &[
                c32(op::CREATE_HANDLE),
                c8(u8::try_from(resource_class::UAV).unwrap()),
                c32(0),
                c32(0),
                c1(false),
            ],
        );
        match mode {
            "straight_line" => {
                let v0 = emit_load(handle, c32(0));
                let v1 = emit_load(handle, c32(1));
                emit_store(handle, c32(2), b.fadd(v0, v1));
                b.ret_void();
            }
            "loop_carried" => {
                let loop_bb = cs_fn.append_block(cx, c"loop").unwrap();
                let exit_bb = cs_fn.append_block(cx, c"exit").unwrap();
                b.br(loop_bb);
                b.position_at_end(loop_bb);
                let i = b.phi(i32_ty);
                b.add_incoming(i, c32(0), entry_bb);
                let v = emit_load(handle, i);
                let next = b.add(i, c32(1));
                emit_store(handle, next, v);
                b.add_incoming(i, next, loop_bb);
                let cond = b.icmp(sys::INT_ULT, next, c32(8));
                b.cond_br(cond, loop_bb, exit_bb);
                b.position_at_end(exit_bb);
                b.ret_void();
            }
            "same_block_raw" => {
                emit_store(handle, c32(0), cx.const_real(f32_ty, 1.0));
                let v = emit_load(handle, c32(0));
                emit_store(handle, c32(1), v);
                b.ret_void();
            }
            "dynamic_index" => {
                let thread_id = declare_dx_op(m, b"dx.op.threadId.i32", i32_ty, &[i32_ty, i32_ty]);
                let tid = b.call(thread_id, &[c32(op::THREAD_ID), c32(0)]);
                let dyn_handle = b.call(
                    create_handle,
                    &[
                        c32(op::CREATE_HANDLE),
                        c8(u8::try_from(resource_class::UAV).unwrap()),
                        c32(0),
                        tid,
                        c1(false),
                    ],
                );
                emit_store(handle, c32(0), cx.const_real(f32_ty, 1.0));
                let v = emit_load(dyn_handle, c32(0));
                emit_store(dyn_handle, c32(1), v);
                b.ret_void();
            }
            _ => unreachable!(),
        }
    });

    let range_size = if mode == "dynamic_index" { 2 } else { 1 };
    let mut flags = airconv_ir::shader_info::UavFlags::default();
    flags.insert(airconv_ir::shader_info::UavFlags::READ);
    flags.insert(airconv_ir::shader_info::UavFlags::WRITTEN);
    let mut info = ShaderInfo::default();
    info.uav_map.insert(
        0,
        airconv_ir::shader_info::UnorderedAccessViewInfo {
            range: airconv_ir::shader_info::ResourceRange {
                range_id: 0,
                lower_bound: 0,
                size: range_size,
                space: 0,
            },
            resource_type: airconv_ir::shader_info::ResourceType::Texture2D,
            scaler_type: airconv_ir::shader_info::ScalerDataType::Float,
            flags,
            structure_stride: 0,
            arg_index: 0,
            arg_metadata_index: u32::MAX,
            arg_counter_index: u32::MAX,
        },
    );
    let entry = EntryInfo {
        kind: shader_kind::COMPUTE,
        sm_major: 6,
        sm_minor: 0,
        name: b"csmain".to_vec(),
        numthreads: [1, 1, 1],
        resources: vec![Resource {
            id: 0,
            cls: resource_class::UAV,
            kind: resource_kind::TEXTURE_2D,
            space: 0,
            lower_bound: 0,
            size: range_size,
            element_type: component_type::F32,
            stride: 0,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        }],
        ..EntryInfo::default()
    };
    let mut ops = std::collections::BTreeSet::new();
    if mode == "dynamic_index" {
        ops.insert(op::THREAD_ID);
    }
    let mut io = Io::default();
    ok(io.add_signature_handlers(
        &entry,
        &ops,
        &std::collections::BTreeSet::new(),
        false,
        false,
    ));
    let shader = DxilShader {
        program_type: shader_kind::COMPUTE,
        info,
        decls: Declarations {
            threadgroup_size: [1, 1, 1],
            ..Declarations::default()
        },
        io,
        bitcode: cs_bc,
        entry,
        lane_index_arg: u32::MAX,
        lane_count_arg: u32::MAX,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: true,
        writes_buffer_uav: true,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 0,
        ps_row_effect_deps: 0,
    };
    // RTS0 1.0: 1 descriptor table with 1 UAV range (u0..u{range_size - 1}).
    let rts0: Vec<u32> = vec![1, 1, 24, 0, 0, 0, 0, 0, 36, 1, 44, 1, range_size, 0, 0, 0];
    let part: Vec<u8> = rts0.iter().flat_map(|w| w.to_le_bytes()).collect();
    let container = container::build(&[(fourcc::RTS0, &part)]).unwrap();
    let root = Sm50ShaderRootSignatureData {
        next: core::ptr::null_mut(),
        r#type: SM50_SHADER_ROOT_SIGNATURE,
        bytecode: container.as_ptr().cast(),
        bytecode_length: container.len(),
    };
    // SAFETY: a chain of one node, which outlives it, as is its bytecode.
    let args = unsafe { ArgChain::walk((&raw const root).cast()) };
    let cx = Context::new();
    let m = ok(convert(&shader, b"csmain", &cx, &args));
    String::from_utf8(m.print()).unwrap()
}

#[test]
fn rw_uav_texture_fence_placement() {
    let cases = [
        ("straight_line", 0),
        ("loop_carried", 1),
        ("same_block_raw", 1),
        ("dynamic_index", 1),
    ];
    for (mode, expected_fences) in cases {
        let ir = compile_rw_uav_cs(mode);
        assert_eq!(
            ir.matches("call void @air.fence_texture_2d(").count(),
            expected_fences,
            "mode {mode}:\n{ir}"
        );
        if expected_fences == 0 {
            assert!(!ir.contains("@air.fence_texture_2d"), "mode {mode}:\n{ir}");
        }
    }
}

fn lower_i16_uav_store(typed_buffer: bool, is_signed: bool) -> String {
    let cx = Context::new();
    let m = module::initialize(&cx, c"i16_store.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let short_ty = tcx.int(16);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let (kind, res_kind, struct_name) = if typed_buffer {
        (
            Kind::TextureBuffer,
            resource_kind::TYPED_BUFFER,
            c"struct._texture_buffer_1d_t",
        )
    } else {
        (
            Kind::Texture2d,
            resource_kind::TEXTURE_2D,
            c"struct._texture_2d_t",
        )
    };
    let tex_ty = tcx.ptr(tcx.named_struct(struct_name), 1);

    let fn_ty = tcx.function(tcx.void(), &[tex_ty, long_ty, int_ty, short_ty], false);
    let function = ok(m.add_function(b"main", fn_ty));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);

    let bindings = StubBindings {
        uav_tex: Some((
            function.param(tcx, 0).unwrap(),
            function.param(tcx, 1).unwrap(),
            kind,
            if is_signed {
                SampleType::Int
            } else {
                SampleType::Uint
            },
        )),
        ..StubBindings::default()
    };
    let idx = function.param(tcx, 2).unwrap();
    let vali16 = function.param(tcx, 3).unwrap();

    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let handle = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::UAV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );
    let call = if typed_buffer {
        let store_fn = declare_dx_op(
            &m,
            b"dx.op.bufferStore.i16",
            tcx.void(),
            &[
                int_ty, handle_ty, int_ty, int_ty, short_ty, short_ty, short_ty, short_ty, byte_ty,
            ],
        );
        b.call(
            store_fn,
            &[
                cx.const_int(int_ty, u64::from(op::BUFFER_STORE), false),
                handle,
                idx,
                cx.undef(int_ty),
                vali16,
                vali16,
                vali16,
                vali16,
                cx.const_int(byte_ty, 0xf, false),
            ],
        )
    } else {
        let store_fn = declare_dx_op(
            &m,
            b"dx.op.textureStore.i16",
            tcx.void(),
            &[
                int_ty, handle_ty, int_ty, int_ty, int_ty, short_ty, short_ty, short_ty, short_ty,
                byte_ty,
            ],
        );
        b.call(
            store_fn,
            &[
                cx.const_int(int_ty, u64::from(op::TEXTURE_STORE), false),
                handle,
                idx,
                idx,
                cx.undef(int_ty),
                vali16,
                vali16,
                vali16,
                vali16,
                cx.const_int(byte_ty, 0xf, false),
            ],
        )
    };
    b.ret_void();

    let elem_ty = if is_signed {
        component_type::I16
    } else {
        component_type::U16
    };
    let entry = EntryInfo {
        kind: shader_kind::COMPUTE,
        resources: vec![Resource {
            id: 0,
            cls: resource_class::UAV,
            kind: res_kind,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: elem_ty,
            stride: 0,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        }],
        ..EntryInfo::default()
    };
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    // SAFETY: `call` is live in `function` and is not reused after `lower`.
    ok(unsafe { lowering.lower(call) });
    String::from_utf8(m.print()).unwrap()
}

#[test]
fn signed_i16_uav_texture_and_typed_buffer_store_uses_sext() {
    let tbuf_signed = lower_i16_uav_store(true, true);
    assert!(tbuf_signed.contains("sext i16 "), "{tbuf_signed}");
    assert!(!tbuf_signed.contains("zext i16 "), "{tbuf_signed}");

    let tex_signed = lower_i16_uav_store(false, true);
    assert!(tex_signed.contains("sext i16 "), "{tex_signed}");
    assert!(!tex_signed.contains("zext i16 "), "{tex_signed}");

    let tbuf_unsigned = lower_i16_uav_store(true, false);
    assert!(tbuf_unsigned.contains("zext i16 "), "{tbuf_unsigned}");
    assert!(!tbuf_unsigned.contains("sext i16 "), "{tbuf_unsigned}");

    let tex_unsigned = lower_i16_uav_store(false, false);
    assert!(tex_unsigned.contains("zext i16 "), "{tex_unsigned}");
    assert!(!tex_unsigned.contains("sext i16 "), "{tex_unsigned}");
}

fn compile_static_sampler_ps(mip_lod_bias: f32) -> String {
    use airconv_ir::{
        container::{self, fourcc},
        metallib,
        shader_info::{ResourceRange, SamplerInfo, ShaderResourceViewInfo},
    };

    use crate::{
        abi::{ArgChain, SM50_SHADER_ROOT_SIGNATURE, Sm50ShaderRootSignatureData},
        dxil::{
            converter::convert,
            signature::Io,
            types::{SignatureElement, semantic_kind},
        },
        llvm::Module,
        writer,
    };

    let build_bc = |build: &dyn Fn(&Context, &Module<'_>)| -> Vec<u8> {
        let cx = Context::new();
        let m = Module::new(&cx, c"static_sampler_ps");
        build(&cx, &m);
        let ml = ok(writer::write(&m, &[]));
        metallib::parse(&ml).unwrap().0
    };
    let ps_bc = build_bc(&|cx, m| {
        let tcx = cx.tcx();
        let (i8_ty, i32_ty, i1_ty, f32_ty) = (tcx.int(8), tcx.int(32), tcx.int(1), tcx.float());
        let handle_ty = tcx.ptr(i8_ty, 0);
        let resret_f32 = tcx.literal_struct(&[f32_ty, f32_ty, f32_ty, f32_ty, i32_ty], false);
        let c1 = |v: bool| cx.const_int(i1_ty, u64::from(v), false);
        let c8 = |v: u8| cx.const_int(i8_ty, u64::from(v), false);
        let c32 = |v: u32| cx.const_int(i32_ty, u64::from(v), false);
        let zero_i = c32(0);

        let create_handle = declare_dx_op(
            m,
            b"dx.op.createHandle",
            handle_ty,
            &[i32_ty, i8_ty, i32_ty, i32_ty, i1_ty],
        );
        let load_in = declare_dx_op(
            m,
            b"dx.op.loadInput.f32",
            f32_ty,
            &[i32_ty, i32_ty, i32_ty, i8_ty, i32_ty],
        );
        let store_out = declare_dx_op(
            m,
            b"dx.op.storeOutput.f32",
            tcx.void(),
            &[i32_ty, i32_ty, i32_ty, i8_ty, f32_ty],
        );
        let sample_fn = declare_dx_op(
            m,
            b"dx.op.sample.f32",
            resret_f32,
            &[
                i32_ty, handle_ty, handle_ty, f32_ty, f32_ty, f32_ty, f32_ty, i32_ty, i32_ty,
                i32_ty, f32_ty,
            ],
        );
        let sample_bias_fn = declare_dx_op(
            m,
            b"dx.op.sampleBias.f32",
            resret_f32,
            &[
                i32_ty, handle_ty, handle_ty, f32_ty, f32_ty, f32_ty, f32_ty, i32_ty, i32_ty,
                i32_ty, f32_ty, f32_ty,
            ],
        );
        let sample_level_fn = declare_dx_op(
            m,
            b"dx.op.sampleLevel.f32",
            resret_f32,
            &[
                i32_ty, handle_ty, handle_ty, f32_ty, f32_ty, f32_ty, f32_ty, i32_ty, i32_ty,
                i32_ty, f32_ty,
            ],
        );
        let sample_grad_fn = declare_dx_op(
            m,
            b"dx.op.sampleGrad.f32",
            resret_f32,
            &[
                i32_ty, handle_ty, handle_ty, f32_ty, f32_ty, f32_ty, f32_ty, i32_ty, i32_ty,
                i32_ty, f32_ty, f32_ty, f32_ty, f32_ty, f32_ty, f32_ty, f32_ty,
            ],
        );
        let sample_cmp_fn = declare_dx_op(
            m,
            b"dx.op.sampleCmp.f32",
            resret_f32,
            &[
                i32_ty, handle_ty, handle_ty, f32_ty, f32_ty, f32_ty, f32_ty, i32_ty, i32_ty,
                i32_ty, f32_ty, f32_ty,
            ],
        );
        let sample_cmp_lz_fn = declare_dx_op(
            m,
            b"dx.op.sampleCmpLevelZero.f32",
            resret_f32,
            &[
                i32_ty, handle_ty, handle_ty, f32_ty, f32_ty, f32_ty, f32_ty, i32_ty, i32_ty,
                i32_ty, f32_ty,
            ],
        );

        let ps_fn = ok(m.add_function(b"psmain", tcx.function(tcx.void(), &[], false)));
        let b = Builder::new(cx);
        let entry_bb = ps_fn.append_block(cx, c"entry").unwrap();
        b.position_at_end(entry_bb);

        let tex = b.call(
            create_handle,
            &[
                c32(op::CREATE_HANDLE),
                c8(u8::try_from(resource_class::SRV).unwrap()),
                c32(0),
                c32(0),
                c1(false),
            ],
        );
        let depth_tex = b.call(
            create_handle,
            &[
                c32(op::CREATE_HANDLE),
                c8(u8::try_from(resource_class::SRV).unwrap()),
                c32(1),
                c32(1),
                c1(false),
            ],
        );
        let samp = b.call(
            create_handle,
            &[
                c32(op::CREATE_HANDLE),
                c8(u8::try_from(resource_class::SAMPLER).unwrap()),
                c32(0),
                c32(0),
                c1(false),
            ],
        );
        let coord = b.call(
            load_in,
            &[c32(op::LOAD_INPUT), c32(0), zero_i, c8(0), cx.undef(i32_ty)],
        );
        let extra = b.call(
            load_in,
            &[c32(op::LOAD_INPUT), c32(0), zero_i, c8(1), cx.undef(i32_ty)],
        );
        let undef_f = cx.undef(f32_ty);

        let r0 = b.extract_value(
            b.call(
                sample_fn,
                &[
                    c32(op::SAMPLE),
                    tex,
                    samp,
                    coord,
                    coord,
                    undef_f,
                    undef_f,
                    zero_i,
                    zero_i,
                    zero_i,
                    undef_f,
                ],
            ),
            0,
        );
        let r1 = b.extract_value(
            b.call(
                sample_bias_fn,
                &[
                    c32(op::SAMPLE_BIAS),
                    tex,
                    samp,
                    coord,
                    coord,
                    undef_f,
                    undef_f,
                    zero_i,
                    zero_i,
                    zero_i,
                    extra,
                    undef_f,
                ],
            ),
            0,
        );
        let r2 = b.extract_value(
            b.call(
                sample_level_fn,
                &[
                    c32(op::SAMPLE_LEVEL),
                    tex,
                    samp,
                    coord,
                    coord,
                    undef_f,
                    undef_f,
                    zero_i,
                    zero_i,
                    zero_i,
                    extra,
                ],
            ),
            0,
        );
        let r3 = b.extract_value(
            b.call(
                sample_grad_fn,
                &[
                    c32(op::SAMPLE_GRAD),
                    tex,
                    samp,
                    coord,
                    coord,
                    undef_f,
                    undef_f,
                    zero_i,
                    zero_i,
                    zero_i,
                    extra,
                    extra,
                    undef_f,
                    extra,
                    extra,
                    undef_f,
                    undef_f,
                ],
            ),
            0,
        );
        let r4 = b.extract_value(
            b.call(
                sample_cmp_fn,
                &[
                    c32(op::SAMPLE_CMP),
                    depth_tex,
                    samp,
                    coord,
                    coord,
                    undef_f,
                    undef_f,
                    zero_i,
                    zero_i,
                    zero_i,
                    extra,
                    undef_f,
                ],
            ),
            0,
        );
        let r5 = b.extract_value(
            b.call(
                sample_cmp_lz_fn,
                &[
                    c32(op::SAMPLE_CMP_LEVEL_ZERO),
                    depth_tex,
                    samp,
                    coord,
                    coord,
                    undef_f,
                    undef_f,
                    zero_i,
                    zero_i,
                    zero_i,
                    extra,
                ],
            ),
            0,
        );

        let sum = b.fadd(b.fadd(b.fadd(r0, r1), b.fadd(r2, r3)), b.fadd(r4, r5));
        let _ = b.call(
            store_out,
            &[c32(op::STORE_OUTPUT), c32(0), zero_i, c8(0), sum],
        );
        b.ret_void();
    });

    let mut info = ShaderInfo::default();
    info.srv_map.insert(
        0,
        ShaderResourceViewInfo {
            range: ResourceRange {
                range_id: 0,
                lower_bound: 0,
                size: 1,
                space: 0,
            },
            resource_type: airconv_ir::shader_info::ResourceType::Texture2D,
            scaler_type: airconv_ir::shader_info::ScalerDataType::Float,
            read: false,
            sampled: true,
            compared: false,
            structure_stride: 0,
            arg_index: 0,
            arg_metadata_index: u32::MAX,
        },
    );
    info.srv_map.insert(
        1,
        ShaderResourceViewInfo {
            range: ResourceRange {
                range_id: 1,
                lower_bound: 1,
                size: 1,
                space: 0,
            },
            resource_type: airconv_ir::shader_info::ResourceType::Texture2D,
            scaler_type: airconv_ir::shader_info::ScalerDataType::Float,
            read: false,
            sampled: false,
            compared: true,
            structure_stride: 0,
            arg_index: 1,
            arg_metadata_index: u32::MAX,
        },
    );
    info.sampler_map.insert(
        0,
        SamplerInfo {
            range: ResourceRange {
                range_id: 0,
                lower_bound: 0,
                size: 1,
                space: 0,
            },
            arg_index: 0,
            arg_cube_index: u32::MAX,
            arg_metadata_index: u32::MAX,
        },
    );

    let entry = EntryInfo {
        kind: shader_kind::PIXEL,
        sm_major: 6,
        sm_minor: 0,
        name: b"psmain".to_vec(),
        inputs: vec![SignatureElement {
            id: 0,
            name: b"TEXCOORD".to_vec(),
            semantic_indices: vec![0],
            ty: component_type::F32,
            kind: semantic_kind::ARBITRARY,
            interpolation: 2,
            rows: 1,
            cols: 2,
            start_row: 0,
            start_col: 0,
        }],
        outputs: vec![SignatureElement {
            id: 0,
            name: b"SV_Target".to_vec(),
            semantic_indices: vec![0],
            ty: component_type::F32,
            kind: semantic_kind::TARGET,
            interpolation: 0,
            rows: 1,
            cols: 1,
            start_row: 0,
            start_col: 0,
        }],
        resources: vec![
            Resource {
                id: 0,
                cls: resource_class::SRV,
                kind: resource_kind::TEXTURE_2D,
                space: 0,
                lower_bound: 0,
                size: 1,
                element_type: component_type::F32,
                stride: 0,
                cbuffer_size: 0,
                flags: ResourceFlags::NONE,
                heap_props: [0; 2],
            },
            Resource {
                id: 1,
                cls: resource_class::SRV,
                kind: resource_kind::TEXTURE_2D,
                space: 0,
                lower_bound: 1,
                size: 1,
                element_type: component_type::F32,
                stride: 0,
                cbuffer_size: 0,
                flags: ResourceFlags::NONE,
                heap_props: [0; 2],
            },
            Resource {
                id: 0,
                cls: resource_class::SAMPLER,
                kind: resource_kind::SAMPLER,
                space: 0,
                lower_bound: 0,
                size: 1,
                element_type: 0,
                stride: 0,
                cbuffer_size: 0,
                flags: ResourceFlags::COMPARISON_SAMPLER,
                heap_props: [0; 2],
            },
        ],
        ..EntryInfo::default()
    };
    let ops = [
        op::LOAD_INPUT,
        op::STORE_OUTPUT,
        op::SAMPLE,
        op::SAMPLE_BIAS,
        op::SAMPLE_LEVEL,
        op::SAMPLE_GRAD,
        op::SAMPLE_CMP,
        op::SAMPLE_CMP_LEVEL_ZERO,
    ]
    .into_iter()
    .collect();
    let mut io = Io::default();
    ok(io.add_signature_handlers(
        &entry,
        &ops,
        &std::collections::BTreeSet::new(),
        false,
        false,
    ));
    let shader = DxilShader {
        program_type: shader_kind::PIXEL,
        info,
        decls: Declarations::default(),
        io,
        bitcode: ps_bc,
        entry,
        lane_index_arg: u32::MAX,
        lane_count_arg: u32::MAX,
        include_helper_lanes: false,
        quads_2d: false,
        gs_locks: 0,
        capture_hash: 0,
        writes_uav: false,
        writes_buffer_uav: false,
        vs_reads_texture_bit: 0,
        ps_non_target_effect_bit: 0,
        ps_row_effect_deps: 0,
    };

    // RTS0 1.0: 1 descriptor table with 2 SRVs (t0..t1) + 1 static sampler (s0).
    let rts0: Vec<u32> = vec![
        1,
        1,
        24,
        1,
        64,
        0,
        0,
        0,
        36,
        1,
        44,
        0,
        2,
        0,
        0,
        0,
        // StaticSampler: filter, u, v, w, mip_lod_bias, max_aniso, comp, border, min_lod, max_lod, reg, space, vis
        0x15,
        1,
        1,
        1,
        mip_lod_bias.to_bits(),
        1,
        1,
        0,
        0,
        0x7f7f_ffff,
        0,
        0,
        0,
    ];
    let part: Vec<u8> = rts0.iter().flat_map(|w| w.to_le_bytes()).collect();
    let container = container::build(&[(fourcc::RTS0, &part)]).unwrap();
    let root = Sm50ShaderRootSignatureData {
        next: core::ptr::null_mut(),
        r#type: SM50_SHADER_ROOT_SIGNATURE,
        bytecode: container.as_ptr().cast(),
        bytecode_length: container.len(),
    };
    // SAFETY: a chain of one node, which outlives it, as is its bytecode.
    let args = unsafe { ArgChain::walk((&raw const root).cast()) };
    let cx = Context::new();
    let m = ok(convert(&shader, b"psmain", &cx, &args));
    String::from_utf8(m.print()).unwrap()
}

#[test]
fn static_sampler_mip_lod_bias_constant_folding() {
    let has_sampler_field2_gep = |ir: &str| {
        ir.lines().any(|line| {
            line.contains("getelementptr { ptr addrspace(2), ptr addrspace(2), i64, i64 }")
                && line.ends_with(", i32 2")
        })
    };

    let ir_zero = compile_static_sampler_ps(0.0);
    // Static sampler metadata (field 2) is constant-folded: no GEP/load from static_samplers[0].2.
    assert!(
        !has_sampler_field2_gep(&ir_zero),
        "expected no field2 GEP on static sampler:\n{ir_zero}"
    );
    // Zero MipLODBias folds away exp2, gradient scale fmul, and bias/level fadd (only the 5 output sum fadds remain).
    assert!(
        !ir_zero.contains("air.exp2") && !ir_zero.contains("air.fast_exp2"),
        "{ir_zero}"
    );
    assert!(
        !ir_zero
            .lines()
            .any(|l| l.contains("fmul ") && l.contains("<2 x float>")),
        "{ir_zero}"
    );
    assert_eq!(
        ir_zero.matches("= fadd ").count(),
        5,
        "expected only output sum fadds:\n{ir_zero}"
    );

    let ir_bias = compile_static_sampler_ps(1.5);
    assert!(
        !has_sampler_field2_gep(&ir_bias),
        "expected no field2 GEP on static sampler even for non-zero bias:\n{ir_bias}"
    );
    assert!(ir_bias.contains("1.500000e+00"), "{ir_bias}");
    // 5 output sum fadds + 2 (sampleBias + sampleLevel) = 7 fadds, and gradient scaling by 2^1.5.
    assert_eq!(
        ir_bias.matches("= fadd ").count(),
        7,
        "expected bias fadds for 1.5:\n{ir_bias}"
    );
    assert!(
        ir_bias.contains("air.fast_exp2.f32(float 1.500000e+00)"),
        "expected air.fast_exp2(1.5) for sampleGrad:\n{ir_bias}"
    );
    assert_eq!(
        ir_bias
            .lines()
            .filter(|l| l.contains("fmul ") && l.contains("<2 x float>"))
            .count(),
        2,
        "expected 2 gradient scale fmuls:\n{ir_bias}"
    );
    // Descriptor table, texture handle/metadata, and static sampler loads carry !invariant.load.
    let all_const_loads = ir_bias
        .lines()
        .filter(|l| l.contains("load ") && l.contains("ptr addrspace(2)"))
        .count();
    let inv_loads = ir_bias
        .lines()
        .filter(|l| {
            l.contains("load ") && l.contains("ptr addrspace(2)") && l.contains("!invariant.load")
        })
        .count();
    assert!(
        inv_loads >= 8 && all_const_loads == inv_loads,
        "expected !invariant.load on rootsig/descriptor/static_sampler loads ({inv_loads}/{all_const_loads}):\n{ir_bias}"
    );
}

#[test]
fn cbuffer_load_legacy_uses_align16_and_invariant_only_on_constant_space() {
    let run_case = |cbuf_addrspace: u32| {
        let cx = Context::new();
        let m = module::initialize(&cx, c"cbufload_legacy.air");
        let tcx = cx.tcx();
        let types = AirTypes::new(tcx);
        let handle_ty = tcx.ptr(tcx.int(8), 0);
        let byte_ty = tcx.int(8);
        let bool_ty = tcx.int(1);
        let int_ty = tcx.int(32);
        let float_ty = tcx.float();
        let cbuf_ptr_ty = tcx.ptr(tcx.array(types.int4, 16), cbuf_addrspace);
        let srv_buf_ty = tcx.ptr(byte_ty, 1);

        let fn_ty = tcx.function(tcx.void(), &[cbuf_ptr_ty, srv_buf_ty, int_ty], false);
        let function = ok(m.add_function(b"main", fn_ty));
        let entry_bb = function.append_block(&cx, c"entry").unwrap();
        let b = Builder::new(&cx);
        b.position_at_end(entry_bb);
        let air = AirBuilder::new(&b, &m, &types, 0);

        let bindings = StubBindings {
            cbuf: Some(function.param(tcx, 0).unwrap()),
            buf: Some(function.param(tcx, 1).unwrap()),
            buf_meta: Some(cx.const_int(tcx.int(64), 0xffff, false)),
            ..StubBindings::default()
        };
        let dyn_reg = function.param(tcx, 2).unwrap();

        let create_handle = declare_dx_op(
            &m,
            b"dx.op.createHandle",
            handle_ty,
            &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
        );
        let cbuf_handle = b.call(
            create_handle,
            &[
                cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
                cx.const_int(byte_ty, u64::from(resource_class::CBUFFER), false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(bool_ty, 0, false),
            ],
        );
        let srv_handle = b.call(
            create_handle,
            &[
                cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
                cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(bool_ty, 0, false),
            ],
        );

        let legacy_ret = tcx.literal_struct(&[float_ty, float_ty, float_ty, float_ty], false);
        let legacy_fn = declare_dx_op(
            &m,
            b"dx.op.cbufferLoadLegacy.f32",
            legacy_ret,
            &[int_ty, handle_ty, int_ty],
        );
        let legacy_call = b.call(
            legacy_fn,
            &[
                cx.const_int(int_ty, u64::from(op::C_BUFFER_LOAD_LEGACY), false),
                cbuf_handle,
                dyn_reg,
            ],
        );
        let raw_ret = tcx.literal_struct(&[int_ty, int_ty, int_ty, int_ty, int_ty], false);
        let buf_load_fn = declare_dx_op(
            &m,
            b"dx.op.bufferLoad.i32",
            raw_ret,
            &[int_ty, handle_ty, int_ty, int_ty],
        );
        let buf_load_call = b.call(
            buf_load_fn,
            &[
                cx.const_int(int_ty, u64::from(op::BUFFER_LOAD), false),
                srv_handle,
                dyn_reg,
                cx.undef(int_ty),
            ],
        );
        b.ret_void();

        let mut entry = make_entry();
        entry.resources.push(Resource {
            id: 0,
            cls: resource_class::SRV,
            kind: resource_kind::TYPED_BUFFER,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: component_type::I32,
            stride: 0,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        });
        let shader = make_shader(entry);
        let res = Resources::default();
        let conv = Converter {
            air: &air,
            ir: &b,
            function,
            binding: &bindings,
            res: &res,
            types: &types,
            pso_sample_mask: u32::MAX,
            shader_type: 5,
            metal_version: SM50_SHADER_METAL_320,
            geometry: None,
        };
        let lowering = Lowering {
            conv: &conv,
            dxil: &shader,
            io: &shader.io,
            lane_index_arg: shader.lane_index_arg,
            lane_count_arg: shader.lane_count_arg,
            entry: &shader.entry,
            vertex_outputs: None,
            uav_fences: None,
            position_slice: None,
            live_vertex_outputs: [u32::MAX; 4],
            dead_ps_targets: 0,
            caches: LowerCaches::default(),
        };
        // SAFETY: `legacy_call` is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(legacy_call) });
        // SAFETY: `buf_load_call` is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(buf_load_call) });
        String::from_utf8(m.print()).unwrap()
    };

    let ir_const = run_case(2);
    assert!(
        ir_const.lines().any(|l| {
            l.contains("load <4 x i32>, ptr addrspace(2) ")
                && l.contains(", align 16, !invariant.load")
        }),
        "expected align 16 + !invariant.load on addrspace(2) C_BUFFER_LOAD_LEGACY:\n{ir_const}"
    );
    assert!(
        !ir_const
            .lines()
            .any(|l| l.contains("ptr addrspace(1)") && l.contains("!invariant.load")),
        "must never attach !invariant.load to addrspace(1) loads:\n{ir_const}"
    );

    let ir_dev = run_case(1);
    assert!(
        !ir_dev.contains("!invariant.load"),
        "must never attach !invariant.load when cbuf pointer is in addrspace(1):\n{ir_dev}"
    );
}

#[test]
fn calculate_lod_and_compute_coarse_respect_dx_precise_and_safe_fmf() {
    use crate::air::builder::MemoryAccess;

    struct CalcLodBindings<'cx> {
        tex_handle: Val<'cx>,
        tex_meta: Val<'cx>,
        sampler: Val<'cx>,
        sampler_meta: Val<'cx>,
    }

    impl<'cx> BindingMap<'cx> for CalcLodBindings<'cx> {
        fn constant_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<ConstantBufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn sampler(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<SamplerDescriptor<'cx>>, Error> {
            Ok(Some(SamplerDescriptor {
                sampler: self.sampler,
                cube_sampler: self.sampler,
                metadata: self.sampler_meta,
            }))
        }

        fn srv_texture(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
            Ok(Some(TextureDescriptor {
                handle: self.tex_handle,
                metadata: self.tex_meta,
                global_coherent: false,
                kind: Kind::Texture2d,
                kind_logical: Kind::Texture2d,
                memory_access: MemoryAccess::Sample,
                sample_type: SampleType::Float,
                buffer_address: None,
            }))
        }

        fn uav_texture(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn srv_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn uav_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn uav_counter(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<CounterDescriptor<'cx>>, Error> {
            Ok(None)
        }
    }

    let lower_case = |precise: bool| {
        let cx = Context::new();
        let m = module::initialize(&cx, c"calc_lod_precise.air");
        let tcx = cx.tcx();
        let types = AirTypes::new(tcx);
        let handle_ty = tcx.ptr(tcx.int(8), 0);
        let byte_ty = tcx.int(8);
        let bool_ty = tcx.int(1);
        let int_ty = tcx.int(32);
        let float_ty = tcx.float();
        let tex_ty = tcx.ptr(tcx.named_struct(c"struct._texture_2d_t"), 1);
        let samp_ty = tcx.ptr(tcx.named_struct(c"struct._sampler_t"), 2);
        let long_ty = tcx.int(64);

        let function = ok(m.add_function(
            b"main",
            tcx.function(tcx.void(), &[tex_ty, samp_ty, long_ty, float_ty], false),
        ));
        let entry_bb = function.append_block(&cx, c"entry").unwrap();
        let b = Builder::new(&cx);
        b.position_at_end(entry_bb);
        let air = AirBuilder::new(&b, &m, &types, 0).with_fragment(false);

        let bindings = CalcLodBindings {
            tex_handle: function.param(tcx, 0).unwrap(),
            tex_meta: function.param(tcx, 2).unwrap(),
            sampler: function.param(tcx, 1).unwrap(),
            sampler_meta: cx.const_int(long_ty, u64::from(f32::to_bits(1.5)), false),
        };
        let coord = function.param(tcx, 3).unwrap();

        let create_handle = declare_dx_op(
            &m,
            b"dx.op.createHandle",
            handle_ty,
            &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
        );
        let tex = b.call(
            create_handle,
            &[
                cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
                cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(bool_ty, 0, false),
            ],
        );
        let samp = b.call(
            create_handle,
            &[
                cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
                cx.const_int(byte_ty, u64::from(resource_class::SAMPLER), false),
                cx.const_int(int_ty, 1, false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(bool_ty, 0, false),
            ],
        );

        let lod_fn = declare_dx_op(
            &m,
            b"dx.op.calculateLod",
            float_ty,
            &[
                int_ty, handle_ty, handle_ty, float_ty, float_ty, float_ty, bool_ty,
            ],
        );
        let lod_call = b.call(
            lod_fn,
            &[
                cx.const_int(int_ty, u64::from(op::CALCULATE_LOD), false),
                tex,
                samp,
                coord,
                coord,
                cx.undef(float_ty),
                cx.const_int(bool_ty, 1, false),
            ],
        );
        if precise {
            let md_name = b"dx.precise";
            // SAFETY: `cx` is live; `md_name` holds its length.
            let kind = unsafe {
                sys::get_md_kind_id_in_context(
                    cx.raw(),
                    md_name.as_ptr().cast(),
                    u32::try_from(md_name.len()).unwrap(),
                )
            };
            let node = cx.md_node(&[]);
            // SAFETY: `node` is a valid metadata value of this context.
            let md_val = unsafe { sys::metadata_as_value(cx.raw(), node) };
            // SAFETY: `lod_call` is a live call instruction in this context.
            unsafe { sys::set_metadata(lod_call.raw(), kind, md_val) };
        }
        b.ret_void();

        let mut entry = make_entry();
        entry.kind = shader_kind::COMPUTE;
        entry.resources = vec![
            Resource {
                id: 0,
                cls: resource_class::SRV,
                kind: resource_kind::TEXTURE_2D,
                space: 0,
                lower_bound: 0,
                size: 1,
                element_type: component_type::F32,
                stride: 0,
                cbuffer_size: 0,
                flags: ResourceFlags::NONE,
                heap_props: [0; 2],
            },
            Resource {
                id: 1,
                cls: resource_class::SAMPLER,
                kind: resource_kind::SAMPLER,
                space: 0,
                lower_bound: 0,
                size: 1,
                element_type: 0,
                stride: 0,
                cbuffer_size: 0,
                flags: ResourceFlags::NONE,
                heap_props: [0; 2],
            },
        ];
        let shader = make_shader(entry);
        let res = Resources::default();
        let conv = Converter {
            air: &air,
            ir: &b,
            function,
            binding: &bindings,
            res: &res,
            types: &types,
            pso_sample_mask: u32::MAX,
            shader_type: 5,
            metal_version: SM50_SHADER_METAL_320,
            geometry: None,
        };
        let lowering = Lowering {
            conv: &conv,
            dxil: &shader,
            io: &shader.io,
            lane_index_arg: shader.lane_index_arg,
            lane_count_arg: shader.lane_count_arg,
            entry: &shader.entry,
            vertex_outputs: None,
            uav_fences: None,
            position_slice: None,
            live_vertex_outputs: [u32::MAX; 4],
            dead_ps_targets: 0,
            caches: LowerCaches::default(),
        };
        // SAFETY: `lod_call` is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(lod_call) });
        String::from_utf8(m.print()).unwrap()
    };

    let fast_ir = lower_case(false);
    assert!(fast_ir.contains("@air.fast_log2.f32"), "{fast_ir}");
    assert!(
        fast_ir.contains("fmul reassoc nsz arcp contract afn <2 x float>"),
        "{fast_ir}"
    );
    assert!(
        fast_ir.contains("fmul reassoc nsz arcp contract afn float"),
        "{fast_ir}"
    );
    assert!(
        !fast_ir.contains("nnan") && !fast_ir.contains("ninf"),
        "{fast_ir}"
    );

    let precise_ir = lower_case(true);
    assert!(precise_ir.contains("@air.log2.f32"), "{precise_ir}");
    assert!(!precise_ir.contains("@air.fast_log2.f32"), "{precise_ir}");
    assert!(!precise_ir.contains("reassoc"), "{precise_ir}");
    assert!(!precise_ir.contains("contract"), "{precise_ir}");
}

#[test]
fn gep_byte_offsets_use_zext_not_sext() {
    let cx = Context::new();
    let m = module::initialize(&cx, c"zext_gep.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let float_ty = tcx.float();
    let cbuf_ptr_ty = tcx.ptr(tcx.array(types.int4, 16), 2);
    let buf_ptr_ty = tcx.ptr(byte_ty, 1);

    let function = ok(m.add_function(
        b"main",
        tcx.function(
            tcx.void(),
            &[cbuf_ptr_ty, buf_ptr_ty, long_ty, int_ty],
            false,
        ),
    ));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);
    let dyn_off = function.param(tcx, 3).unwrap();

    let bindings = StubBindings {
        cbuf: Some(function.param(tcx, 0).unwrap()),
        buf: Some(function.param(tcx, 1).unwrap()),
        buf_meta: Some(function.param(tcx, 2).unwrap()),
        ..StubBindings::default()
    };

    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let cbuf_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::CBUFFER), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );
    let srv_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );

    let cbuf_fn = declare_dx_op(
        &m,
        b"dx.op.cbufferLoad.f32",
        float_ty,
        &[int_ty, handle_ty, int_ty, int_ty],
    );
    let cbuf_dyn = b.call(
        cbuf_fn,
        &[
            cx.const_int(int_ty, u64::from(op::C_BUFFER_LOAD), false),
            cbuf_h,
            dyn_off,
            cx.const_int(int_ty, 4, false),
        ],
    );
    let cbuf_high = b.call(
        cbuf_fn,
        &[
            cx.const_int(int_ty, u64::from(op::C_BUFFER_LOAD), false),
            cbuf_h,
            cx.const_int(int_ty, 0x8000_0010, false),
            cx.const_int(int_ty, 4, false),
        ],
    );

    let resret = tcx.literal_struct(&[int_ty, int_ty, int_ty, int_ty, int_ty], false);
    let raw_fn = declare_dx_op(
        &m,
        b"dx.op.rawBufferLoad.i32",
        resret,
        &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
    );
    let raw_dyn = b.call(
        raw_fn,
        &[
            cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
            srv_h,
            dyn_off,
            cx.undef(int_ty),
            cx.const_int(byte_ty, 1, false),
            cx.const_int(int_ty, 4, false),
        ],
    );
    let raw_high = b.call(
        raw_fn,
        &[
            cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
            srv_h,
            cx.const_int(int_ty, 0x8000_0010, false),
            cx.undef(int_ty),
            cx.const_int(byte_ty, 1, false),
            cx.const_int(int_ty, 4, false),
        ],
    );
    b.ret_void();

    let mut entry = make_entry();
    entry.resources.push(Resource {
        id: 0,
        cls: resource_class::SRV,
        kind: resource_kind::RAW_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: 0,
        stride: 0,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    });
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for call in [cbuf_dyn, cbuf_high, raw_dyn, raw_high] {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    let ir = String::from_utf8(m.print()).unwrap();
    assert!(
        !ir.contains("sext i32"),
        "must never sign-extend byte offsets:\n{ir}"
    );
    assert_eq!(ir.matches("zext i32 %3 to i64").count(), 2, "{ir}");
    assert!(
        ir.contains("i64 2147483664"),
        "0x80000010 must zero-extend to +2147483664:\n{ir}"
    );
}

#[test]
fn structured_buffer_same_element_shares_single_bounds_check() {
    let cx = Context::new();
    let m = module::initialize(&cx, c"struct_elem.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let float_ty = tcx.float();
    let buf_ptr_ty = tcx.ptr(byte_ty, 1);

    let function = ok(m.add_function(
        b"main",
        tcx.function(
            tcx.void(),
            &[buf_ptr_ty, long_ty, int_ty, tcx.ptr(float_ty, 1)],
            false,
        ),
    ));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);
    let idx = function.param(tcx, 2).unwrap();
    let out_ptr = function.param(tcx, 3).unwrap();

    let bindings = StubBindings {
        buf: Some(function.param(tcx, 0).unwrap()),
        buf_meta: Some(function.param(tcx, 1).unwrap()),
        ..StubBindings::default()
    };

    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let srv_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );

    let resret = tcx.literal_struct(&[float_ty, float_ty, float_ty, float_ty, int_ty], false);
    let raw_fn = declare_dx_op(
        &m,
        b"dx.op.rawBufferLoad.f32",
        resret,
        &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
    );
    let mut calls = Vec::new();
    let mut acc = cx.const_real(float_ty, 0.0);
    for (eoff, mask) in [(0_u64, 0xf_u64), (16, 0x3), (48, 0xf), (272, 0x1)] {
        let c = b.call(
            raw_fn,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                srv_h,
                idx,
                cx.const_int(int_ty, eoff, false),
                cx.const_int(byte_ty, mask, false),
                cx.const_int(int_ty, 16, false),
            ],
        );
        acc = b.fadd(acc, b.extract_value(c, 0));
        calls.push(c);
    }
    b.aligned_store(acc, out_ptr, 4);
    b.ret_void();

    let mut entry = make_entry();
    entry.resources.push(Resource {
        id: 0,
        cls: resource_class::SRV,
        kind: resource_kind::STRUCTURED_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: 0,
        stride: 288,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    });
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for call in calls {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    // SAFETY: `function` is live and handle calls are unused after lowering.
    unsafe { Lowering::cleanup(function.val().raw()) };
    let ir = String::from_utf8(m.print()).unwrap();
    assert_eq!(
        ir.matches(" select i1 ").count(),
        1,
        "expected exactly ONE bounds-check select shared across all 4 fields:\n{ir}"
    );
    assert!(ir.contains(", 288\n"), "expected stride 288 check:\n{ir}");
    assert_eq!(ir.matches("icmp ule i32").count(), 1, "{ir}");
    assert!(
        !ir.contains("cluster.fast"),
        "same-element must stay branchless:\n{ir}"
    );
}

#[test]
fn known_max_u32_proves_no_wrap_for_raw_buffer_mul_add() {
    assert!(module::wave3_opt_enabled());

    let cx = Context::new();
    let m = module::initialize(&cx, c"m");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let buf_ptr_ty = tcx.ptr(byte_ty, 1);

    let function = ok(m.add_function(
        b"main",
        tcx.function(
            tcx.void(),
            &[buf_ptr_ty, long_ty, int_ty, tcx.ptr(int_ty, 1)],
            false,
        ),
    ));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);
    let packed = function.param(tcx, 2).unwrap();
    // Non-nuw mul: `(packed & 0x003f_ffff) * 704 = 0xafff_fd40` (+ 80) stays within `u32::MAX`.
    let masked = b.and(packed, cx.const_int(int_ty, 0x003f_ffff, false));
    let base = b.mul(masked, cx.const_int(int_ty, 704, false));
    let out_ptr = function.param(tcx, 3).unwrap();

    let bindings = StubBindings {
        buf: Some(function.param(tcx, 0).unwrap()),
        buf_meta: Some(function.param(tcx, 1).unwrap()),
        ..StubBindings::default()
    };
    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let srv_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );

    let resret = tcx.literal_struct(&[int_ty, int_ty, int_ty, int_ty, int_ty], false);
    let raw_fn = declare_dx_op(
        &m,
        b"dx.op.rawBufferLoad.i32",
        resret,
        &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
    );
    let addr_zero = base;
    let addr_eighty = b.add(base, cx.const_int(int_ty, 80, false));
    let c0 = b.call(
        raw_fn,
        &[
            cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
            srv_h,
            addr_zero,
            cx.undef(int_ty),
            cx.const_int(byte_ty, 0xf, false),
            cx.const_int(int_ty, 4, false),
        ],
    );
    let c1 = b.call(
        raw_fn,
        &[
            cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
            srv_h,
            addr_eighty,
            cx.undef(int_ty),
            cx.const_int(byte_ty, 0xf, false),
            cx.const_int(int_ty, 4, false),
        ],
    );
    let sum = b.add(b.extract_value(c0, 0), b.extract_value(c1, 0));
    b.aligned_store(sum, out_ptr, 4);
    b.ret_void();

    let mut entry = make_entry();
    entry.resources.push(Resource {
        id: 0,
        cls: resource_class::SRV,
        kind: resource_kind::RAW_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: 0,
        stride: 0,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    });
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for call in [c0, c1] {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    // SAFETY: `function` is live and handle calls are unused after lowering.
    unsafe { Lowering::cleanup(function.val().raw()) };
    assert_module_verified(&m);
    let ir = String::from_utf8(m.print()).unwrap();
    assert!(!ir.contains("raw.fast") && !ir.contains("raw.slow"), "{ir}");
    assert_eq!(
        ir.matches("zext i32").count(),
        1,
        "expected known_max_u32 to share one base_ptr_i8 zext across +0 and +80:\n{ir}"
    );
}

#[test]
fn structured_buffer_srv_elem_ptr_reused_across_dominating_branch() {
    assert!(module::wave3_opt_enabled());

    let cx = Context::new();
    let m = module::initialize(&cx, c"m");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let buf_ptr_ty = tcx.ptr(byte_ty, 1);

    let function = ok(m.add_function(
        b"main",
        tcx.function(
            tcx.void(),
            &[buf_ptr_ty, long_ty, int_ty, bool_ty, tcx.ptr(int_ty, 1)],
            false,
        ),
    ));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let then_bb = function.append_block(&cx, c"then_bb").unwrap();
    let done_bb = function.append_block(&cx, c"done_bb").unwrap();

    let elem_idx = function.param(tcx, 2).unwrap();
    let branch_flag = function.param(tcx, 3).unwrap();
    let out_ptr = function.param(tcx, 4).unwrap();

    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);
    let bindings = StubBindings {
        buf: Some(function.param(tcx, 0).unwrap()),
        buf_meta: Some(function.param(tcx, 1).unwrap()),
        ..StubBindings::default()
    };
    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let srv_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );
    let resret = tcx.literal_struct(&[int_ty, int_ty, int_ty, int_ty, int_ty], false);
    let raw_fn = declare_dx_op(
        &m,
        b"dx.op.rawBufferLoad.i32",
        resret,
        &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
    );
    let c0 = b.call(
        raw_fn,
        &[
            cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
            srv_h,
            elem_idx,
            cx.const_int(int_ty, 0, false),
            cx.const_int(byte_ty, 0x3, false),
            cx.const_int(int_ty, 8, false),
        ],
    );
    let v0 = b.extract_value(c0, 0);
    b.cond_br(branch_flag, then_bb, done_bb);

    b.position_at_end(then_bb);
    let c1 = b.call(
        raw_fn,
        &[
            cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
            srv_h,
            elem_idx,
            cx.const_int(int_ty, 8, false),
            cx.const_int(byte_ty, 0x3, false),
            cx.const_int(int_ty, 8, false),
        ],
    );
    let v1 = b.extract_value(c1, 0);
    let sum_then = b.add(v0, v1);
    b.br(done_bb);

    b.position_at_end(done_bb);
    let phi = b.phi(int_ty);
    b.add_incoming(phi, v0, entry_bb);
    b.add_incoming(phi, sum_then, then_bb);
    b.aligned_store(phi, out_ptr, 4);
    b.ret_void();

    let mut entry = make_entry();
    entry.resources.push(Resource {
        id: 0,
        cls: resource_class::SRV,
        kind: resource_kind::STRUCTURED_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: 0,
        stride: 16,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    });
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let caches = LowerCaches::default();
    caches
        .idom
        .borrow_mut()
        .insert(then_bb.raw(), entry_bb.raw());
    caches
        .idom
        .borrow_mut()
        .insert(done_bb.raw(), entry_bb.raw());
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches,
    };
    for call in [c0, c1] {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    // SAFETY: `function` is live and handle calls are unused after lowering.
    unsafe { Lowering::cleanup(function.val().raw()) };
    assert_module_verified(&m);
    let ir = String::from_utf8(m.print()).unwrap();
    assert_eq!(
        ir.matches(" select i1 ").count(),
        1,
        "expected cross-block dominator sharing to emit ONE bounds check:\n{ir}"
    );
    let (_, then_part) = ir.split_once("then_bb:").expect(&ir);
    let (then_body, _) = then_part.split_once("done_bb:").expect(&ir);
    assert_eq!(
        then_body.matches("select ").count(),
        0,
        "expected dominated branch to reuse entry bounds check:\n{ir}"
    );
    assert!(
        then_body.contains("load <2 x i32>, ptr addrspace(1)"),
        "expected dominated branch load from shared base pointer:\n{ir}"
    );
}

fn assert_module_verified(m: &crate::llvm::Module<'_>) {
    let mut verify_msg = core::ptr::null_mut();
    // SAFETY: `m` is live and `verify_msg` is writable.
    let broken =
        unsafe { sys::verify_module(m.raw(), sys::RETURN_STATUS_ACTION, &raw mut verify_msg) };
    if !verify_msg.is_null() {
        // SAFETY: `verify_msg` is a NUL-terminated error message.
        let text = unsafe { core::ffi::CStr::from_ptr(verify_msg) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: `verify_msg` is disposed once.
        unsafe { sys::dispose_message(verify_msg) };
        assert_eq!(broken, 0, "{text}");
    }
    assert_eq!(broken, 0);
}

#[test]
fn raw_buffer_loads_same_base_add_coalesce_bounds_check() {
    let cx = Context::new();
    let m = module::initialize(&cx, c"m");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let buf_ptr_ty = tcx.ptr(byte_ty, 1);

    let function = ok(m.add_function(
        b"main",
        tcx.function(
            tcx.void(),
            &[buf_ptr_ty, long_ty, int_ty, tcx.ptr(int_ty, 1)],
            false,
        ),
    ));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);
    let base = function.param(tcx, 2).unwrap();
    let out_ptr = function.param(tcx, 3).unwrap();

    let bindings = StubBindings {
        buf: Some(function.param(tcx, 0).unwrap()),
        buf_meta: Some(function.param(tcx, 1).unwrap()),
        ..StubBindings::default()
    };
    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let srv_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );

    let resret = tcx.literal_struct(&[int_ty, int_ty, int_ty, int_ty, int_ty], false);
    let raw_fn = declare_dx_op(
        &m,
        b"dx.op.rawBufferLoad.i32",
        resret,
        &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
    );

    let mut calls = Vec::new();
    let mut acc = cx.const_int(int_ty, 0, false);
    for off in [0_u64, 16, 32] {
        let addr = if off == 0 {
            base
        } else {
            b.add(base, cx.const_int(int_ty, off, false))
        };
        let c = b.call(
            raw_fn,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                srv_h,
                addr,
                cx.const_int(int_ty, 0, false),
                cx.const_int(byte_ty, 0x3, false),
                cx.const_int(int_ty, 8, false),
            ],
        );
        acc = b.add(acc, b.extract_value(c, 0));
        calls.push(c);
    }
    b.aligned_store(acc, out_ptr, 4);
    b.ret_void();

    let mut entry = make_entry();
    entry.resources.push(Resource {
        id: 0,
        cls: resource_class::SRV,
        kind: resource_kind::RAW_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: 0,
        stride: 0,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    });
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for call in calls {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    // SAFETY: `function` is live and handle calls are unused after lowering.
    unsafe { Lowering::cleanup(function.val().raw()) };
    let ir = String::from_utf8(m.print()).unwrap();
    assert_module_verified(&m);
    assert!(!ir.contains("raw.fast") && !ir.contains("raw.slow"), "{ir}");
    assert!(
        !ir.contains("cluster.fast") && !ir.contains("cluster.slow"),
        "{ir}"
    );
    assert_eq!(ir.matches("load <2 x i32>").count(), 3, "{ir}");
    assert_eq!(ir.matches("select i1 ").count(), 3, "{ir}");
}

#[test]
fn raw_buffer_loads_or_shl_coalesce_bounds_check() {
    let cx = Context::new();
    let m = module::initialize(&cx, c"m");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let buf_ptr_ty = tcx.ptr(byte_ty, 1);

    let function = ok(m.add_function(
        b"main",
        tcx.function(
            tcx.void(),
            &[buf_ptr_ty, long_ty, int_ty, tcx.ptr(int_ty, 1)],
            false,
        ),
    ));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);
    let idx = function.param(tcx, 2).unwrap();
    let base = b.shl(idx, cx.const_int(int_ty, 6, false));
    let out_ptr = function.param(tcx, 3).unwrap();

    let bindings = StubBindings {
        buf: Some(function.param(tcx, 0).unwrap()),
        buf_meta: Some(function.param(tcx, 1).unwrap()),
        ..StubBindings::default()
    };
    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let srv_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );

    let resret = tcx.literal_struct(&[int_ty, int_ty, int_ty, int_ty, int_ty], false);
    let raw_fn = declare_dx_op(
        &m,
        b"dx.op.rawBufferLoad.i32",
        resret,
        &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
    );

    let mut calls = Vec::new();
    let mut acc = cx.const_int(int_ty, 0, false);
    for off in [16_u64, 32, 48] {
        let addr = b.or(base, cx.const_int(int_ty, off, false));
        let c = b.call(
            raw_fn,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                srv_h,
                addr,
                cx.const_int(int_ty, 0, false),
                cx.const_int(byte_ty, 0xf, false),
                cx.const_int(int_ty, 16, false),
            ],
        );
        acc = b.add(acc, b.extract_value(c, 0));
        calls.push(c);
    }
    b.aligned_store(acc, out_ptr, 4);
    b.ret_void();

    let mut entry = make_entry();
    entry.resources.push(Resource {
        id: 0,
        cls: resource_class::SRV,
        kind: resource_kind::RAW_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: 0,
        stride: 0,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    });
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for call in calls {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    // SAFETY: `function` is live and handle calls are unused after lowering.
    unsafe { Lowering::cleanup(function.val().raw()) };
    let ir = String::from_utf8(m.print()).unwrap();
    assert_module_verified(&m);
    assert!(!ir.contains("raw.fast") && !ir.contains("raw.slow"), "{ir}");
    assert_eq!(ir.matches("zext i32").count(), 1, "{ir}");
    assert_eq!(ir.matches("load <4 x i32>").count(), 3, "{ir}");
    assert_eq!(ir.matches("select i1 ").count(), 3, "{ir}");
}

#[test]
fn raw_buffer_loads_do_not_emit_cluster_cfg_diamonds() {
    let cx = Context::new();
    let m = module::initialize(&cx, c"raw_no_cluster.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let buf_ptr_ty = tcx.ptr(byte_ty, 1);

    let function = ok(m.add_function(
        b"main",
        tcx.function(
            tcx.void(),
            &[buf_ptr_ty, long_ty, int_ty, tcx.ptr(int_ty, 1)],
            false,
        ),
    ));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);
    let base_idx = function.param(tcx, 2).unwrap();
    let out_ptr = function.param(tcx, 3).unwrap();

    let bindings = StubBindings {
        buf: Some(function.param(tcx, 0).unwrap()),
        buf_meta: Some(function.param(tcx, 1).unwrap()),
        ..StubBindings::default()
    };
    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let srv_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );

    let resret = tcx.literal_struct(&[int_ty, int_ty, int_ty, int_ty, int_ty], false);
    let raw_fn = declare_dx_op(
        &m,
        b"dx.op.rawBufferLoad.i32",
        resret,
        &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
    );

    let base_bytes = b.shl(base_idx, cx.const_int(int_ty, 4, false));
    let off_add = b.add(base_bytes, cx.const_int(int_ty, 16, false));
    let off_or = b.or(base_bytes, cx.const_int(int_ty, 12, false));

    let mut calls = Vec::new();
    let mut sum = cx.const_int(int_ty, 0, false);
    for off in [cx.const_int(int_ty, 0, false), base_bytes, off_add, off_or] {
        let c = b.call(
            raw_fn,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                srv_h,
                off,
                cx.undef(int_ty),
                cx.const_int(byte_ty, 0x1, false),
                cx.const_int(int_ty, 4, false),
            ],
        );
        sum = b.add(sum, b.extract_value(c, 0));
        calls.push(c);
    }
    b.aligned_store(sum, out_ptr, 4);
    b.ret_void();

    let mut entry = make_entry();
    entry.resources = vec![Resource {
        id: 0,
        cls: resource_class::SRV,
        kind: resource_kind::RAW_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: 0,
        stride: 0,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    }];
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for call in calls {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    // SAFETY: `function` is live and handle calls are unused after lowering.
    unsafe { Lowering::cleanup(function.val().raw()) };

    let ir = String::from_utf8(m.print()).unwrap();
    assert!(
        !ir.contains("cluster.fast") && !ir.contains("cluster.slow"),
        "raw buffer loads must stay branchless without cluster CFG diamonds:\n{ir}"
    );
    assert!(!ir.contains("sext i32"), "{ir}");
    assert!(
        ir.contains("zext i32 ") && ir.contains(" to i64"),
        "expected zext i32 ... to i64 byte-offset GEP:\n{ir}"
    );
    assert!(ir.contains("getelementptr i8, ptr addrspace(1)"), "{ir}");
}

#[test]
fn structured_buffer_load_uses_natural_alignment_up_to_16_bytes() {
    let align_case = |kind: u32, stride: u32, eoff: u64| -> (u32, String) {
        let cx = Context::new();
        let m = module::initialize(&cx, c"struct_align.air");
        let tcx = cx.tcx();
        let types = AirTypes::new(tcx);
        let handle_ty = tcx.ptr(tcx.int(8), 0);
        let byte_ty = tcx.int(8);
        let bool_ty = tcx.int(1);
        let int_ty = tcx.int(32);
        let long_ty = tcx.int(64);
        let float_ty = tcx.float();
        let buf_ptr_ty = tcx.ptr(byte_ty, 1);

        let function = ok(m.add_function(
            b"main",
            tcx.function(
                tcx.void(),
                &[buf_ptr_ty, long_ty, int_ty, tcx.ptr(float_ty, 1)],
                false,
            ),
        ));
        let entry_bb = function.append_block(&cx, c"entry").unwrap();
        let b = Builder::new(&cx);
        b.position_at_end(entry_bb);
        let air = AirBuilder::new(&b, &m, &types, 0);
        let idx = function.param(tcx, 2).unwrap();
        let out_ptr = function.param(tcx, 3).unwrap();

        let bindings = StubBindings {
            buf: Some(function.param(tcx, 0).unwrap()),
            buf_meta: Some(function.param(tcx, 1).unwrap()),
            ..StubBindings::default()
        };
        let create_handle = declare_dx_op(
            &m,
            b"dx.op.createHandle",
            handle_ty,
            &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
        );
        let srv_h = b.call(
            create_handle,
            &[
                cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
                cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(bool_ty, 0, false),
            ],
        );
        let resret = tcx.literal_struct(&[float_ty, float_ty, float_ty, float_ty, int_ty], false);
        let raw_fn = declare_dx_op(
            &m,
            b"dx.op.rawBufferLoad.f32",
            resret,
            &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
        );
        let call = b.call(
            raw_fn,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                srv_h,
                idx,
                cx.const_int(int_ty, eoff, false),
                cx.const_int(byte_ty, 0xf, false),
                cx.const_int(int_ty, 4, false),
            ],
        );
        b.aligned_store(b.extract_value(call, 0), out_ptr, 4);
        b.ret_void();

        let resource = Resource {
            id: 0,
            cls: resource_class::SRV,
            kind,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: 0,
            stride,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        };
        let view = Handle {
            cls: resource_class::SRV,
            range: 0,
            index: cx.const_int(int_ty, 0, false),
            resource: &resource,
        };
        let computed = effective_struct_load_alignment(&view, call, Some(4), 4);

        let mut entry = make_entry();
        entry.resources = vec![resource];
        let shader = make_shader(entry);
        let res = Resources::default();
        let conv = Converter {
            air: &air,
            ir: &b,
            function,
            binding: &bindings,
            res: &res,
            types: &types,
            pso_sample_mask: u32::MAX,
            shader_type: 5,
            metal_version: SM50_SHADER_METAL_320,
            geometry: None,
        };
        let lowering = Lowering {
            conv: &conv,
            dxil: &shader,
            io: &shader.io,
            lane_index_arg: shader.lane_index_arg,
            lane_count_arg: shader.lane_count_arg,
            entry: &shader.entry,
            vertex_outputs: None,
            uav_fences: None,
            position_slice: None,
            live_vertex_outputs: [u32::MAX; 4],
            dead_ps_targets: 0,
            caches: LowerCaches::default(),
        };
        // SAFETY: `call` is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
        // SAFETY: `function` is live and handle calls are unused after lowering.
        unsafe { Lowering::cleanup(function.val().raw()) };
        (computed, String::from_utf8(m.print()).unwrap())
    };

    if module::wave3_opt_enabled() {
        let (align_16, ir_16) = align_case(resource_kind::STRUCTURED_BUFFER, 16, 0);
        assert_eq!(align_16, 16);
        assert!(
            ir_16.contains("load <4 x float>, ptr addrspace(1) "),
            "{ir_16}"
        );
        assert!(ir_16.contains(", align 16"), "{ir_16}");

        let (align_688_448, ir_688_448) = align_case(resource_kind::STRUCTURED_BUFFER, 688, 448);
        assert_eq!(align_688_448, 16);
        assert!(
            ir_688_448.contains("load <4 x float>, ptr addrspace(1) "),
            "{ir_688_448}"
        );
        assert!(ir_688_448.contains(", align 16"), "{ir_688_448}");

        let (align_688_4, ir_688_4) = align_case(resource_kind::STRUCTURED_BUFFER, 688, 4);
        assert_eq!(align_688_4, 4);
        assert!(
            ir_688_4.contains("load <4 x float>, ptr addrspace(1) "),
            "{ir_688_4}"
        );
        assert!(ir_688_4.contains(", align 4"), "{ir_688_4}");

        let (align_raw, ir_raw) = align_case(resource_kind::RAW_BUFFER, 0, 0);
        assert_eq!(align_raw, 4);
        assert!(
            ir_raw.contains("load <4 x float>, ptr addrspace(1) "),
            "{ir_raw}"
        );
        assert!(ir_raw.contains(", align 4"), "{ir_raw}");
    }
}

#[test]
fn raw_buffer_add_nuw_shares_base_pointer_and_bounds() {
    use core::{ffi::CStr, ptr};

    use super::super::lower::lift;
    use crate::dxil::metadata::{is_call, op_code};

    assert!(module::wave3_opt_enabled());

    let ir_src = c"
declare ptr @dx.op.createHandle(i32, i8, i32, i32, i1)
declare { float, float, float, float, i32 } @dx.op.rawBufferLoad.f32(i32, ptr, i32, i32, i8, i32)

define void @main(ptr addrspace(1) %buf, i64 %meta, i32 %base, ptr addrspace(1) %out) {
entry:
  %h = call ptr @dx.op.createHandle(i32 57, i8 0, i32 0, i32 0, i1 false)
  %off16 = add nuw i32 %base, 16
  %off448 = add nuw i32 %base, 448
  %off464 = add nuw i32 %base, 464
  %r0 = call { float, float, float, float, i32 } @dx.op.rawBufferLoad.f32(i32 139, ptr %h, i32 %base, i32 undef, i8 15, i32 4)
  %r1 = call { float, float, float, float, i32 } @dx.op.rawBufferLoad.f32(i32 139, ptr %h, i32 %off16, i32 undef, i8 15, i32 4)
  %r2 = call { float, float, float, float, i32 } @dx.op.rawBufferLoad.f32(i32 139, ptr %h, i32 %off448, i32 undef, i8 15, i32 4)
  %r3 = call { float, float, float, float, i32 } @dx.op.rawBufferLoad.f32(i32 139, ptr %h, i32 %off464, i32 undef, i8 15, i32 4)
  %v0 = extractvalue { float, float, float, float, i32 } %r0, 0
  %v1 = extractvalue { float, float, float, float, i32 } %r1, 0
  %v2 = extractvalue { float, float, float, float, i32 } %r2, 0
  %v3 = extractvalue { float, float, float, float, i32 } %r3, 0
  %s01 = fadd float %v0, %v1
  %s23 = fadd float %v2, %v3
  %sum = fadd float %s01, %s23
  store float %sum, ptr addrspace(1) %out, align 4
  ret void
}
";
    let cx = Context::new();
    let mut raw_m = ptr::null_mut();
    let mut msg = ptr::null_mut();
    // SAFETY: `ir_src` is NUL-terminated and outlives the buffer; `"ir"` is NUL-terminated.
    let buf = unsafe {
        sys::create_memory_buffer_with_memory_range(
            ir_src.as_ptr(),
            ir_src.count_bytes(),
            c"ir".as_ptr(),
            1,
        )
    };
    // SAFETY: `cx` and `buf` are live; `raw_m` and `msg` are writable.
    let failed = unsafe { sys::parse_ir_in_context2(cx.raw(), buf, &raw mut raw_m, &raw mut msg) };
    // SAFETY: `buf` was created above and is disposed once.
    unsafe { sys::dispose_memory_buffer(buf) };
    if failed != 0 {
        // SAFETY: `msg` is a NUL-terminated error message from LLVM.
        let text = unsafe { CStr::from_ptr(msg) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: `msg` is disposed once.
        unsafe { sys::dispose_message(msg) };
        panic!("{text}");
    }
    // SAFETY: `raw_m` is a valid module owned here for `cx`.
    let m = unsafe { crate::llvm::Module::from_raw(&cx, raw_m) };
    module::set_up(&m);

    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    // SAFETY: `m` is live and `"main"` is NUL-terminated.
    let raw_fn = unsafe { sys::get_named_function(m.raw(), c"main".as_ptr()) };
    assert!(!raw_fn.is_null());
    // SAFETY: `raw_fn` is a live function of `m`.
    let raw_ty = unsafe { sys::global_get_value_type(raw_fn) };
    // SAFETY: `raw_ty` is the live function type of `raw_fn`.
    let fn_ty = unsafe { tcx.lift(raw_ty) }.unwrap();
    // SAFETY: `raw_fn` is a live function of `m` with type `fn_ty`.
    let function = unsafe { Func::new(raw_fn, fn_ty, tcx.ptr(fn_ty, 0)) };

    let mut calls = Vec::new();
    // SAFETY: `raw_fn` has an entry basic block.
    let entry_bb = unsafe { sys::get_entry_basic_block(raw_fn) };
    // SAFETY: `entry_bb` is a live basic block.
    let mut inst = unsafe { sys::get_first_instruction(entry_bb) };
    while !inst.is_null() {
        if is_call(inst) && op_code(inst) == op::RAW_BUFFER_LOAD {
            calls.push(ok(lift(&cx, inst)));
        }
        // SAFETY: `inst` is a live instruction in `entry_bb`.
        inst = unsafe { sys::get_next_instruction(inst) };
    }
    assert_eq!(calls.len(), 4);

    let b = Builder::new(&cx);
    let air = AirBuilder::new(&b, &m, &types, 0);
    let bindings = StubBindings {
        buf: Some(function.param(tcx, 0).unwrap()),
        buf_meta: Some(function.param(tcx, 1).unwrap()),
        ..StubBindings::default()
    };
    let mut entry = make_entry();
    entry.resources = vec![Resource {
        id: 0,
        cls: resource_class::SRV,
        kind: resource_kind::RAW_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: 0,
        stride: 0,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    }];
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for call in calls {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    // SAFETY: `raw_fn` is live and handle calls are unused after lowering.
    unsafe { Lowering::cleanup(raw_fn) };

    let mut verify_msg = ptr::null_mut();
    // SAFETY: `m` is live and `verify_msg` is writable.
    let broken =
        unsafe { sys::verify_module(m.raw(), sys::RETURN_STATUS_ACTION, &raw mut verify_msg) };
    if !verify_msg.is_null() {
        // SAFETY: `verify_msg` is a NUL-terminated error message.
        let text = unsafe { CStr::from_ptr(verify_msg) }
            .to_string_lossy()
            .into_owned();
        // SAFETY: `verify_msg` is disposed once.
        unsafe { sys::dispose_message(verify_msg) };
        assert_eq!(broken, 0, "{text}");
    }
    assert_eq!(broken, 0);

    let ir = String::from_utf8(m.print()).unwrap();
    assert!(!ir.contains("raw.fast") && !ir.contains("raw.slow"), "{ir}");
    assert!(
        !ir.contains("cluster.fast") && !ir.contains("cluster.slow"),
        "must not emit old cluster CFG diamonds:\n{ir}"
    );
    assert_eq!(
        ir.matches("zext i32 %base to i64").count(),
        1,
        "expected a single shared base zext across all 4 nuw offsets:\n{ir}"
    );
    assert_eq!(
        ir.matches("select i1 ").count(),
        4,
        "expected per-load null selects using shared ok predicate:\n{ir}"
    );
    assert_eq!(
        ir.matches("icmp uge i32 ").count(),
        1,
        "expected 1 shared bounds check across the 4 nuw offsets:\n{ir}"
    );
    assert!(ir.contains("icmp uge i32 %0, 480"), "{ir}");
    assert!(
        !ir.contains("getelementptr i8, ptr addrspace(1) null"),
        "{ir}"
    );
}

#[test]
fn typed_buffer_loads_in_same_block_share_descriptor_and_metadata_unpack() {
    use core::cell::Cell;

    use crate::air::builder::MemoryAccess;

    struct CountingTypedBindings<'cx> {
        handle: Val<'cx>,
        meta: Val<'cx>,
        srv_calls: Cell<u32>,
    }

    impl<'cx> BindingMap<'cx> for CountingTypedBindings<'cx> {
        fn constant_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<ConstantBufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn sampler(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<SamplerDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn srv_texture(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
            self.srv_calls.set(self.srv_calls.get() + 1);
            Ok(Some(TextureDescriptor {
                handle: self.handle,
                metadata: self.meta,
                global_coherent: false,
                kind: Kind::TextureBuffer,
                kind_logical: Kind::TextureBuffer,
                memory_access: MemoryAccess::Read,
                sample_type: SampleType::Float,
                buffer_address: None,
            }))
        }

        fn uav_texture(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn srv_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn uav_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn uav_counter(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<CounterDescriptor<'cx>>, Error> {
            Ok(None)
        }
    }

    assert!(module::wave3_opt_enabled());

    let cx = Context::new();
    let m = module::initialize(&cx, c"tbuf_cache.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let float_ty = tcx.float();
    let tex_ty = tcx.ptr(tcx.named_struct(c"struct._texture_buffer_1d_t"), 1);
    let resret_f32 = tcx.literal_struct(&[float_ty, float_ty, float_ty, float_ty, int_ty], false);

    let fn_ty = tcx.function(
        tcx.void(),
        &[tex_ty, long_ty, int_ty, tcx.ptr(float_ty, 1)],
        false,
    );
    let function = ok(m.add_function(b"main", fn_ty));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);

    let bindings = CountingTypedBindings {
        handle: function.param(tcx, 0).unwrap(),
        meta: function.param(tcx, 1).unwrap(),
        srv_calls: Cell::new(0),
    };
    let idx = function.param(tcx, 2).unwrap();
    let out_ptr = function.param(tcx, 3).unwrap();

    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let srv_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );
    let load_fn = declare_dx_op(
        &m,
        b"dx.op.bufferLoad.f32",
        resret_f32,
        &[int_ty, handle_ty, int_ty, int_ty],
    );
    let mut calls = Vec::new();
    let mut sum = cx.const_real(float_ty, 0.0);
    for off in [0_u64, 1, 2] {
        let elem_idx = if off == 0 {
            idx
        } else {
            b.add(idx, cx.const_int(int_ty, off, false))
        };
        let c = b.call(
            load_fn,
            &[
                cx.const_int(int_ty, u64::from(op::BUFFER_LOAD), false),
                srv_h,
                elem_idx,
                cx.undef(int_ty),
            ],
        );
        sum = b.fadd(sum, b.extract_value(c, 0));
        calls.push(c);
    }
    b.aligned_store(sum, out_ptr, 4);
    b.ret_void();

    let mut entry = make_entry();
    entry.resources = vec![Resource {
        id: 0,
        cls: resource_class::SRV,
        kind: resource_kind::TYPED_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: component_type::F32,
        stride: 0,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    }];
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for call in calls {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    // SAFETY: `function` is live and handle calls are unused after lowering.
    unsafe { Lowering::cleanup(function.val().raw()) };

    assert_eq!(bindings.srv_calls.get(), 1);
    let ir = String::from_utf8(m.print()).unwrap();
    assert_eq!(
        ir.matches("lshr i64").count(),
        1,
        "expected one shared metadata unpack (high):\n{ir}"
    );
    assert_eq!(
        ir.matches("trunc i64").count(),
        2,
        "expected one shared low trunc and one high trunc:\n{ir}"
    );
    assert_eq!(ir.matches("icmp uge i32 ").count(), 3, "{ir}");
    assert_eq!(
        ir.matches("call { <4 x float>, i8 } @air.read_texture_buffer_1d")
            .count(),
        3,
        "{ir}"
    );
}

#[test]
fn cbuffer_load_legacy_same_row_in_block_reuses_constant_load() {
    use core::cell::Cell;

    struct CountingCbufBindings<'cx> {
        cbuf: Val<'cx>,
        calls: Cell<u32>,
    }

    impl<'cx> BindingMap<'cx> for CountingCbufBindings<'cx> {
        fn constant_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<ConstantBufferDescriptor<'cx>>, Error> {
            self.calls.set(self.calls.get() + 1);
            Ok(Some(ConstantBufferDescriptor { pointer: self.cbuf }))
        }

        fn sampler(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<SamplerDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn srv_texture(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn uav_texture(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn srv_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn uav_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn uav_counter(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<CounterDescriptor<'cx>>, Error> {
            Ok(None)
        }
    }

    assert!(module::wave3_opt_enabled());

    let cx = Context::new();
    let m = module::initialize(&cx, c"cbuf_row_cache.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let float_ty = tcx.float();
    let cbuf_ptr_ty = tcx.ptr(tcx.array(types.int4, 16), 2);

    let fn_ty = tcx.function(tcx.void(), &[cbuf_ptr_ty, tcx.ptr(float_ty, 1)], false);
    let function = ok(m.add_function(b"main", fn_ty));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);

    let bindings = CountingCbufBindings {
        cbuf: function.param(tcx, 0).unwrap(),
        calls: Cell::new(0),
    };
    let out_ptr = function.param(tcx, 1).unwrap();

    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let cbuf_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::CBUFFER), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );
    let legacy_ret = tcx.literal_struct(&[float_ty, float_ty, float_ty, float_ty], false);
    let legacy_fn = declare_dx_op(
        &m,
        b"dx.op.cbufferLoadLegacy.f32",
        legacy_ret,
        &[int_ty, handle_ty, int_ty],
    );

    let mut calls = Vec::new();
    let mut sum = cx.const_real(float_ty, 0.0);
    for comp in 0..3_u32 {
        let c = b.call(
            legacy_fn,
            &[
                cx.const_int(int_ty, u64::from(op::C_BUFFER_LOAD_LEGACY), false),
                cbuf_h,
                cx.const_int(int_ty, 1, false),
            ],
        );
        sum = b.fadd(sum, b.extract_value(c, comp));
        calls.push(c);
    }
    b.aligned_store(sum, out_ptr, 4);
    b.ret_void();

    let shader = make_shader(make_entry());
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for call in calls {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    // SAFETY: `function` is live and handle calls are unused after lowering.
    unsafe { Lowering::cleanup(function.val().raw()) };

    assert_eq!(bindings.calls.get(), 1);
    let ir = String::from_utf8(m.print()).unwrap();
    let row_loads = ir
        .lines()
        .filter(|l| l.contains("load <4 x i32>, ptr addrspace(2) "))
        .count();
    assert_eq!(row_loads, 1, "expected single cached row load:\n{ir}");
    assert!(ir.contains(", align 16, !invariant.load"), "{ir}");
}

#[test]
fn sample_calls_in_same_block_share_sampler_descriptor() {
    use core::cell::Cell;

    struct CountingSamplerBindings<'cx> {
        tex: Val<'cx>,
        tex_meta: Val<'cx>,
        samp: Val<'cx>,
        samp_meta: Val<'cx>,
        srv_calls: Cell<u32>,
        sampler_calls: Cell<u32>,
    }

    impl<'cx> BindingMap<'cx> for CountingSamplerBindings<'cx> {
        fn constant_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<ConstantBufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn sampler(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<SamplerDescriptor<'cx>>, Error> {
            self.sampler_calls.set(self.sampler_calls.get() + 1);
            Ok(Some(SamplerDescriptor {
                sampler: self.samp,
                cube_sampler: self.samp,
                metadata: self.samp_meta,
            }))
        }

        fn srv_texture(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
            self.srv_calls.set(self.srv_calls.get() + 1);
            Ok(Some(TextureDescriptor {
                handle: self.tex,
                metadata: self.tex_meta,
                global_coherent: false,
                kind: Kind::Texture2d,
                kind_logical: Kind::Texture2d,
                memory_access: MemoryAccess::Read,
                sample_type: SampleType::Float,
                buffer_address: None,
            }))
        }

        fn uav_texture(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn srv_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn uav_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn uav_counter(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<CounterDescriptor<'cx>>, Error> {
            Ok(None)
        }
    }

    assert!(module::wave3_opt_enabled());

    let cx = Context::new();
    let m = module::initialize(&cx, c"sampler_cache.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let float_ty = tcx.float();
    let tex_ty = tcx.ptr(tcx.named_struct(c"struct._texture_2d_t"), 1);
    let samp_ty = tcx.ptr(tcx.named_struct(c"struct._sampler_t"), 2);
    let resret_f32 = tcx.literal_struct(&[float_ty, float_ty, float_ty, float_ty, int_ty], false);

    let fn_ty = tcx.function(
        tcx.void(),
        &[tex_ty, long_ty, samp_ty, long_ty, tcx.ptr(float_ty, 1)],
        false,
    );
    let function = ok(m.add_function(b"main", fn_ty));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);

    let bindings = CountingSamplerBindings {
        tex: function.param(tcx, 0).unwrap(),
        tex_meta: function.param(tcx, 1).unwrap(),
        samp: function.param(tcx, 2).unwrap(),
        samp_meta: function.param(tcx, 3).unwrap(),
        srv_calls: Cell::new(0),
        sampler_calls: Cell::new(0),
    };
    let out_ptr = function.param(tcx, 4).unwrap();

    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let tex_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );
    let samp_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SAMPLER), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );
    let sample_fn = declare_dx_op(
        &m,
        b"dx.op.sample.f32",
        resret_f32,
        &[
            int_ty, handle_ty, handle_ty, float_ty, float_ty, float_ty, float_ty, int_ty, int_ty,
            int_ty, float_ty,
        ],
    );

    let mut calls = Vec::new();
    let mut sum = cx.const_real(float_ty, 0.0);
    for u in [0.25_f64, 0.75] {
        let c = b.call(
            sample_fn,
            &[
                cx.const_int(int_ty, u64::from(op::SAMPLE), false),
                tex_h,
                samp_h,
                cx.const_real(float_ty, u),
                cx.const_real(float_ty, 0.5),
                cx.undef(float_ty),
                cx.undef(float_ty),
                cx.const_int(int_ty, 0, false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(int_ty, 0, false),
                cx.undef(float_ty),
            ],
        );
        sum = b.fadd(sum, b.extract_value(c, 0));
        calls.push(c);
    }
    b.aligned_store(sum, out_ptr, 4);
    b.ret_void();

    let mut entry = make_entry();
    entry.kind = shader_kind::PIXEL;
    entry.resources = vec![
        Resource {
            id: 0,
            cls: resource_class::SRV,
            kind: resource_kind::TEXTURE_2D,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: component_type::F32,
            stride: 0,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        },
        Resource {
            id: 0,
            cls: resource_class::SAMPLER,
            kind: resource_kind::SAMPLER,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: 0,
            stride: 0,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        },
    ];
    let mut shader = make_shader(entry);
    shader.program_type = shader_kind::PIXEL;
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 0,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for call in calls {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    // SAFETY: `function` is live and handle calls are unused after lowering.
    unsafe { Lowering::cleanup(function.val().raw()) };

    assert_eq!(bindings.srv_calls.get(), 1);
    assert_eq!(bindings.sampler_calls.get(), 1);
    let ir = String::from_utf8(m.print()).unwrap();
    assert_eq!(
        ir.matches("call { <4 x float>, i8 } @air.sample").count(),
        2,
        "{ir}"
    );
}

#[test]
fn structured_buffer_stride_16_shares_bounds_check() {
    assert!(module::wave3_opt_enabled());

    let cx = Context::new();
    let m = module::initialize(&cx, c"struct_16_shared.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let buf_ptr_ty = tcx.ptr(byte_ty, 1);

    let function = ok(m.add_function(
        b"main",
        tcx.function(
            tcx.void(),
            &[buf_ptr_ty, long_ty, int_ty, tcx.ptr(int_ty, 1)],
            false,
        ),
    ));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0);
    let idx = function.param(tcx, 2).unwrap();
    let out_ptr = function.param(tcx, 3).unwrap();

    let bindings = StubBindings {
        buf: Some(function.param(tcx, 0).unwrap()),
        buf_meta: Some(function.param(tcx, 1).unwrap()),
        ..StubBindings::default()
    };
    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let srv_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );

    let resret = tcx.literal_struct(&[int_ty, int_ty, int_ty, int_ty, int_ty], false);
    let raw_fn = declare_dx_op(
        &m,
        b"dx.op.rawBufferLoad.i32",
        resret,
        &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
    );

    let mut calls = Vec::new();
    let mut acc = cx.const_int(int_ty, 0, false);
    for eoff in [0_u64, 8] {
        let c = b.call(
            raw_fn,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                srv_h,
                idx,
                cx.const_int(int_ty, eoff, false),
                cx.const_int(byte_ty, 0x3, false),
                cx.const_int(int_ty, 8, false),
            ],
        );
        acc = b.add(acc, b.extract_value(c, 0));
        calls.push(c);
    }
    b.aligned_store(acc, out_ptr, 4);
    b.ret_void();

    let mut entry = make_entry();
    entry.resources.push(Resource {
        id: 0,
        cls: resource_class::SRV,
        kind: resource_kind::STRUCTURED_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: 0,
        stride: 16,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    });
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for call in calls {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    // SAFETY: `function` is live and handle calls are unused after lowering.
    unsafe { Lowering::cleanup(function.val().raw()) };
    let ir = String::from_utf8(m.print()).unwrap();
    assert_eq!(
        ir.matches(" select i1 ").count(),
        1,
        "expected exactly ONE bounds-check select shared for stride=16:\n{ir}"
    );
    assert!(ir.contains(", 16\n"), "expected stride 16 check:\n{ir}");
    assert_eq!(ir.matches("icmp ule i32").count(), 1, "{ir}");
    assert!(
        !ir.contains("cluster.fast"),
        "same-element must stay branchless:\n{ir}"
    );
}

#[test]
fn structured_buffer_compute_writes_uav_reuses_elem_ptr_across_blocks_without_invariant() {
    assert!(module::wave3_opt_enabled());

    for cls in [resource_class::SRV, resource_class::UAV] {
        let cx = Context::new();
        let m = module::initialize(&cx, c"struct_uav_dom.air");
        let tcx = cx.tcx();
        let types = AirTypes::new(tcx);
        let handle_ty = tcx.ptr(tcx.int(8), 0);
        let byte_ty = tcx.int(8);
        let bool_ty = tcx.int(1);
        let int_ty = tcx.int(32);
        let long_ty = tcx.int(64);
        let buf_ptr_ty = tcx.ptr(byte_ty, 1);

        let function = ok(m.add_function(
            b"main",
            tcx.function(
                tcx.void(),
                &[buf_ptr_ty, long_ty, int_ty, bool_ty, tcx.ptr(int_ty, 1)],
                false,
            ),
        ));
        let entry_bb = function.append_block(&cx, c"entry").unwrap();
        let then_bb = function.append_block(&cx, c"then_bb").unwrap();
        let done_bb = function.append_block(&cx, c"done_bb").unwrap();

        let elem_idx = function.param(tcx, 2).unwrap();
        let branch_flag = function.param(tcx, 3).unwrap();
        let out_ptr = function.param(tcx, 4).unwrap();

        let b = Builder::new(&cx);
        b.position_at_end(entry_bb);
        let air = AirBuilder::new(&b, &m, &types, 0);
        let bindings = StubBindings {
            buf: Some(function.param(tcx, 0).unwrap()),
            buf_meta: Some(function.param(tcx, 1).unwrap()),
            ..StubBindings::default()
        };
        let create_handle = declare_dx_op(
            &m,
            b"dx.op.createHandle",
            handle_ty,
            &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
        );
        let h = b.call(
            create_handle,
            &[
                cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
                cx.const_int(byte_ty, u64::from(cls), false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(bool_ty, 0, false),
            ],
        );
        let resret = tcx.literal_struct(&[int_ty, int_ty, int_ty, int_ty, int_ty], false);
        let raw_fn = declare_dx_op(
            &m,
            b"dx.op.rawBufferLoad.i32",
            resret,
            &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
        );
        let c0 = b.call(
            raw_fn,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                h,
                elem_idx,
                cx.const_int(int_ty, 0, false),
                cx.const_int(byte_ty, 0x3, false),
                cx.const_int(int_ty, 8, false),
            ],
        );
        let v0 = b.extract_value(c0, 0);
        b.cond_br(branch_flag, then_bb, done_bb);

        b.position_at_end(then_bb);
        let c1 = b.call(
            raw_fn,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                h,
                elem_idx,
                cx.const_int(int_ty, 8, false),
                cx.const_int(byte_ty, 0x3, false),
                cx.const_int(int_ty, 8, false),
            ],
        );
        let v1 = b.extract_value(c1, 0);
        let sum_then = b.add(v0, v1);
        b.br(done_bb);

        b.position_at_end(done_bb);
        let phi = b.phi(int_ty);
        b.add_incoming(phi, v0, entry_bb);
        b.add_incoming(phi, sum_then, then_bb);
        b.aligned_store(phi, out_ptr, 4);
        b.ret_void();

        let mut entry = make_entry();
        entry.resources.clear();
        entry.resources.push(Resource {
            id: 0,
            cls,
            kind: resource_kind::STRUCTURED_BUFFER,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: 0,
            stride: 16,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        });
        let mut shader = make_shader(entry);
        shader.writes_uav = true;
        shader.writes_buffer_uav = true;
        let res = Resources::default();
        let conv = Converter {
            air: &air,
            ir: &b,
            function,
            binding: &bindings,
            res: &res,
            types: &types,
            pso_sample_mask: u32::MAX,
            shader_type: 5,
            metal_version: SM50_SHADER_METAL_320,
            geometry: None,
        };
        let caches = LowerCaches::default();
        caches
            .idom
            .borrow_mut()
            .insert(then_bb.raw(), entry_bb.raw());
        caches
            .idom
            .borrow_mut()
            .insert(done_bb.raw(), entry_bb.raw());
        let lowering = Lowering {
            conv: &conv,
            dxil: &shader,
            io: &shader.io,
            lane_index_arg: shader.lane_index_arg,
            lane_count_arg: shader.lane_count_arg,
            entry: &shader.entry,
            vertex_outputs: None,
            uav_fences: None,
            position_slice: None,
            live_vertex_outputs: [u32::MAX; 4],
            dead_ps_targets: 0,
            caches,
        };
        for call in [c0, c1] {
            // SAFETY: each call is live in `function` and is not reused after `lower`.
            ok(unsafe { lowering.lower(call) });
        }
        // SAFETY: `function` is live and handle calls are unused after lowering.
        unsafe { Lowering::cleanup(function.val().raw()) };
        assert_module_verified(&m);
        let ir = String::from_utf8(m.print()).unwrap();
        assert_eq!(
            ir.matches(" select i1 ").count(),
            1,
            "expected cross-block dominator sharing when writes_uav=true (cls={cls}):\n{ir}"
        );
        let (_, then_part) = ir.split_once("then_bb:").expect(&ir);
        let (then_body, _) = then_part.split_once("done_bb:").expect(&ir);
        assert_eq!(
            then_body.matches("select ").count(),
            0,
            "expected dominated branch to reuse entry elem_ptr_i8 (cls={cls}):\n{ir}"
        );
        assert_eq!(
            then_body.matches("icmp ").count(),
            0,
            "expected dominated branch to reuse entry in_bounds (cls={cls}):\n{ir}"
        );
        assert_eq!(
            then_body.matches("mul ").count(),
            0,
            "expected dominated branch to reuse entry stride multiply (cls={cls}):\n{ir}"
        );
        assert!(
            then_body.contains("load <2 x i32>, ptr addrspace(1)"),
            "expected dominated branch load from shared base pointer (cls={cls}):\n{ir}"
        );
        assert!(
            !ir.contains("!invariant.load"),
            "addrspace(1) loads must never emit !invariant.load when writes_uav=true (cls={cls}):\n{ir}"
        );
    }
}

#[test]
fn structured_buffer_coalesces_vec4_and_vec2_loads_branchlessly() {
    enum ElemKind {
        F32,
        I32,
    }

    assert!(module::wave3_opt_enabled());

    let run_case = |stride: u32, loads: &[(u64, u64, ElemKind)]| -> String {
        let cx = Context::new();
        let module = module::initialize(&cx, c"struct_coalesce.air");
        let tcx = cx.tcx();
        let types = AirTypes::new(tcx);
        let handle_ty = tcx.ptr(tcx.int(8), 0);
        let byte_ty = tcx.int(8);
        let bool_ty = tcx.int(1);
        let int_ty = tcx.int(32);
        let long_ty = tcx.int(64);
        let float_ty = tcx.float();
        let buf_ptr_ty = tcx.ptr(byte_ty, 1);

        let function = ok(module.add_function(
            b"main",
            tcx.function(
                tcx.void(),
                &[buf_ptr_ty, long_ty, int_ty, tcx.ptr(float_ty, 1)],
                false,
            ),
        ));
        let entry_bb = function.append_block(&cx, c"entry").unwrap();
        let builder = Builder::new(&cx);
        builder.position_at_end(entry_bb);
        let air = AirBuilder::new(&builder, &module, &types, 0);
        let idx = function.param(tcx, 2).unwrap();
        let out_ptr = function.param(tcx, 3).unwrap();

        let bindings = StubBindings {
            buf: Some(function.param(tcx, 0).unwrap()),
            buf_meta: Some(function.param(tcx, 1).unwrap()),
            ..StubBindings::default()
        };
        let create_handle = declare_dx_op(
            &module,
            b"dx.op.createHandle",
            handle_ty,
            &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
        );
        let srv_h = builder.call(
            create_handle,
            &[
                cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
                cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(bool_ty, 0, false),
            ],
        );
        let f32_resret =
            tcx.literal_struct(&[float_ty, float_ty, float_ty, float_ty, int_ty], false);
        let i32_resret = tcx.literal_struct(&[int_ty, int_ty, int_ty, int_ty, int_ty], false);
        let float_raw_op = declare_dx_op(
            &module,
            b"dx.op.rawBufferLoad.f32",
            f32_resret,
            &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
        );
        let int_raw_op = declare_dx_op(
            &module,
            b"dx.op.rawBufferLoad.i32",
            i32_resret,
            &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
        );

        let mut calls = Vec::new();
        let mut acc = cx.const_real(float_ty, 0.0);
        for &(eoff, mask, ref kind) in loads {
            let callee = match kind {
                ElemKind::F32 => float_raw_op,
                ElemKind::I32 => int_raw_op,
            };
            let call = builder.call(
                callee,
                &[
                    cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                    srv_h,
                    idx,
                    cx.const_int(int_ty, eoff, false),
                    cx.const_int(byte_ty, mask, false),
                    cx.const_int(int_ty, 4, false),
                ],
            );
            for comp in 0..4_u32 {
                if (mask & (1 << comp)) != 0 {
                    let val = builder.extract_value(call, comp);
                    let flt = match kind {
                        ElemKind::F32 => val,
                        ElemKind::I32 => builder.bitcast(val, float_ty),
                    };
                    acc = builder.fadd(acc, flt);
                }
            }
            calls.push(call);
        }
        builder.aligned_store(acc, out_ptr, 4);
        builder.ret_void();

        let mut entry = make_entry();
        entry.resources.push(Resource {
            id: 0,
            cls: resource_class::SRV,
            kind: resource_kind::STRUCTURED_BUFFER,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: 0,
            stride,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        });
        let shader = make_shader(entry);
        let res = Resources::default();
        let conv = Converter {
            air: &air,
            ir: &builder,
            function,
            binding: &bindings,
            res: &res,
            types: &types,
            pso_sample_mask: u32::MAX,
            shader_type: 5,
            metal_version: SM50_SHADER_METAL_320,
            geometry: None,
        };
        let lowering = Lowering {
            conv: &conv,
            dxil: &shader,
            io: &shader.io,
            lane_index_arg: shader.lane_index_arg,
            lane_count_arg: shader.lane_count_arg,
            entry: &shader.entry,
            vertex_outputs: None,
            uav_fences: None,
            position_slice: None,
            live_vertex_outputs: [u32::MAX; 4],
            dead_ps_targets: 0,
            caches: LowerCaches::default(),
        };
        for call in calls {
            // SAFETY: each call is live in `function` and is not reused after `lower`.
            ok(unsafe { lowering.lower(call) });
        }
        // SAFETY: `function` is live and handle calls are unused after lowering.
        unsafe { Lowering::cleanup(function.val().raw()) };
        assert_module_verified(&module);
        String::from_utf8(module.print()).unwrap()
    };

    // float3 + float -> one <4 x i32>, align 16
    let f3_f1 = run_case(
        16,
        &[(0, 0b0111, ElemKind::F32), (12, 0b0001, ElemKind::F32)],
    );
    assert_eq!(
        f3_f1.matches("load <4 x i32>, ptr addrspace(1)").count(),
        1,
        "{f3_f1}"
    );
    assert!(f3_f1.contains("align 16"), "{f3_f1}");
    assert!(!f3_f1.contains("load float, ptr addrspace(1)"), "{f3_f1}");
    assert!(!f3_f1.contains("load <3 x float>"), "{f3_f1}");
    assert_eq!(f3_f1.matches(" select i1 ").count(), 1, "{f3_f1}");
    assert!(!f3_f1.contains("cluster.fast"), "{f3_f1}");

    // float2 + float2 -> one <4 x i32>, align 16
    let f2_f2 = run_case(
        16,
        &[(0, 0b0011, ElemKind::F32), (8, 0b0011, ElemKind::F32)],
    );
    assert_eq!(
        f2_f2.matches("load <4 x i32>, ptr addrspace(1)").count(),
        1,
        "{f2_f2}"
    );
    assert!(f2_f2.contains("align 16"), "{f2_f2}");
    assert!(!f2_f2.contains("load <2 x float>"), "{f2_f2}");
    assert_eq!(f2_f2.matches(" select i1 ").count(), 1, "{f2_f2}");

    // 4 scalars with mixed float/i32 -> one <4 x i32>, align 16
    let mixed_4 = run_case(
        16,
        &[
            (0, 0b0001, ElemKind::F32),
            (4, 0b0001, ElemKind::I32),
            (8, 0b0001, ElemKind::F32),
            (12, 0b0001, ElemKind::I32),
        ],
    );
    assert_eq!(
        mixed_4.matches("load <4 x i32>, ptr addrspace(1)").count(),
        1,
        "{mixed_4}"
    );
    assert!(mixed_4.contains("align 16"), "{mixed_4}");
    assert!(
        !mixed_4.contains("load float, ptr addrspace(1)"),
        "{mixed_4}"
    );
    assert!(!mixed_4.contains("load i32, ptr addrspace(1)"), "{mixed_4}");
    assert_eq!(mixed_4.matches(" select i1 ").count(), 1, "{mixed_4}");

    // Later window coalescing after an uncoalesced first load (eoff=0 then eoff=16+28)
    let second_win = run_case(
        32,
        &[
            (0, 0b1111, ElemKind::I32),
            (16, 0b0111, ElemKind::F32),
            (28, 0b0001, ElemKind::F32),
        ],
    );
    assert_eq!(
        second_win
            .matches("load <4 x i32>, ptr addrspace(1)")
            .count(),
        2,
        "{second_win}"
    );
    assert!(
        !second_win.contains("load float, ptr addrspace(1)"),
        "{second_win}"
    );
    assert!(!second_win.contains("load <3 x float>"), "{second_win}");
    assert_eq!(second_win.matches(" select i1 ").count(), 1, "{second_win}");

    // 2 scalars -> one <2 x i32>, align 8 (both stride=24 and stride=16)
    for stride in [24_u32, 16_u32] {
        let two_s = run_case(
            stride,
            &[(0, 0b0001, ElemKind::F32), (4, 0b0001, ElemKind::I32)],
        );
        assert_eq!(
            two_s.matches("load <2 x i32>, ptr addrspace(1)").count(),
            1,
            "stride={stride}:\n{two_s}"
        );
        assert!(two_s.contains("align 8"), "stride={stride}:\n{two_s}");
        assert!(
            !two_s.contains("load <4 x i32>")
                && !two_s.contains("load float, ptr addrspace(1)")
                && !two_s.contains("load i32, ptr addrspace(1)"),
            "stride={stride}:\n{two_s}"
        );
        assert_eq!(two_s.matches(" select i1 ").count(), 1, "{two_s}");
    }
}

#[test]
fn structured_buffer_does_not_coalesce_across_barrier_or_uav_store() {
    enum Hazard {
        Barrier,
        UavStore,
    }

    assert!(module::wave3_opt_enabled());

    let run_hazard = |hazard: Hazard| -> String {
        let cx = Context::new();
        let m = module::initialize(&cx, c"struct_hazard.air");
        let tcx = cx.tcx();
        let types = AirTypes::new(tcx);
        let handle_ty = tcx.ptr(tcx.int(8), 0);
        let byte_ty = tcx.int(8);
        let bool_ty = tcx.int(1);
        let int_ty = tcx.int(32);
        let long_ty = tcx.int(64);
        let float_ty = tcx.float();
        let buf_ptr_ty = tcx.ptr(byte_ty, 1);

        let function = ok(m.add_function(
            b"main",
            tcx.function(
                tcx.void(),
                &[buf_ptr_ty, long_ty, int_ty, tcx.ptr(float_ty, 1)],
                false,
            ),
        ));
        let entry_bb = function.append_block(&cx, c"entry").unwrap();
        let b = Builder::new(&cx);
        b.position_at_end(entry_bb);
        let air = AirBuilder::new(&b, &m, &types, 0);
        let idx = function.param(tcx, 2).unwrap();
        let out_ptr = function.param(tcx, 3).unwrap();

        let bindings = StubBindings {
            buf: Some(function.param(tcx, 0).unwrap()),
            buf_meta: Some(function.param(tcx, 1).unwrap()),
            ..StubBindings::default()
        };
        let create_handle = declare_dx_op(
            &m,
            b"dx.op.createHandle",
            handle_ty,
            &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
        );
        let cls = match hazard {
            Hazard::Barrier => resource_class::SRV,
            Hazard::UavStore => resource_class::UAV,
        };
        let h = b.call(
            create_handle,
            &[
                cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
                cx.const_int(byte_ty, u64::from(cls), false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(bool_ty, 0, false),
            ],
        );
        let resret_f32 =
            tcx.literal_struct(&[float_ty, float_ty, float_ty, float_ty, int_ty], false);
        let raw_load = declare_dx_op(
            &m,
            b"dx.op.rawBufferLoad.f32",
            resret_f32,
            &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
        );
        let c0 = b.call(
            raw_load,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                h,
                idx,
                cx.const_int(int_ty, 0, false),
                cx.const_int(byte_ty, 0x1, false),
                cx.const_int(int_ty, 4, false),
            ],
        );
        let mid_call = match hazard {
            Hazard::Barrier => {
                let barrier_fn = declare_dx_op(&m, b"dx.op.barrier", tcx.void(), &[int_ty, int_ty]);
                b.call(
                    barrier_fn,
                    &[
                        cx.const_int(int_ty, u64::from(op::BARRIER), false),
                        cx.const_int(int_ty, 1, false),
                    ],
                )
            }
            Hazard::UavStore => {
                let store_fn = declare_dx_op(
                    &m,
                    b"dx.op.rawBufferStore.f32",
                    tcx.void(),
                    &[
                        int_ty, handle_ty, int_ty, int_ty, float_ty, float_ty, float_ty, float_ty,
                        byte_ty, int_ty,
                    ],
                );
                let v0 = b.extract_value(c0, 0);
                b.call(
                    store_fn,
                    &[
                        cx.const_int(int_ty, u64::from(op::RAW_BUFFER_STORE), false),
                        h,
                        idx,
                        cx.const_int(int_ty, 4, false),
                        v0,
                        v0,
                        v0,
                        v0,
                        cx.const_int(byte_ty, 0x1, false),
                        cx.const_int(int_ty, 4, false),
                    ],
                )
            }
        };
        let c1 = b.call(
            raw_load,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                h,
                idx,
                cx.const_int(int_ty, 4, false),
                cx.const_int(byte_ty, 0x1, false),
                cx.const_int(int_ty, 4, false),
            ],
        );
        let sum = b.fadd(b.extract_value(c0, 0), b.extract_value(c1, 0));
        b.aligned_store(sum, out_ptr, 4);
        b.ret_void();

        let mut entry = make_entry();
        entry.resources.clear();
        entry.resources.push(Resource {
            id: 0,
            cls,
            kind: resource_kind::STRUCTURED_BUFFER,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: 0,
            stride: 16,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        });
        let mut shader = make_shader(entry);
        shader.writes_uav = matches!(hazard, Hazard::UavStore);
        shader.writes_buffer_uav = shader.writes_uav;
        let res = Resources::default();
        let conv = Converter {
            air: &air,
            ir: &b,
            function,
            binding: &bindings,
            res: &res,
            types: &types,
            pso_sample_mask: u32::MAX,
            shader_type: 5,
            metal_version: SM50_SHADER_METAL_320,
            geometry: None,
        };
        let lowering = Lowering {
            conv: &conv,
            dxil: &shader,
            io: &shader.io,
            lane_index_arg: shader.lane_index_arg,
            lane_count_arg: shader.lane_count_arg,
            entry: &shader.entry,
            vertex_outputs: None,
            uav_fences: None,
            position_slice: None,
            live_vertex_outputs: [u32::MAX; 4],
            dead_ps_targets: 0,
            caches: LowerCaches::default(),
        };
        for call in [c0, mid_call, c1] {
            // SAFETY: each call is live in `function` and is not reused after `lower`.
            ok(unsafe { lowering.lower(call) });
        }
        // SAFETY: `function` is live and handle calls are unused after lowering.
        unsafe { Lowering::cleanup(function.val().raw()) };
        assert_module_verified(&m);
        String::from_utf8(m.print()).unwrap()
    };

    let barrier_ir = run_hazard(Hazard::Barrier);
    assert_eq!(
        barrier_ir.matches("load float, ptr addrspace(1)").count(),
        2,
        "barrier must prevent value coalescing:\n{barrier_ir}"
    );
    assert!(
        !barrier_ir.contains("load <2 x i32>") && !barrier_ir.contains("load <4 x i32>"),
        "{barrier_ir}"
    );
    assert_eq!(
        barrier_ir.matches(" select i1 ").count(),
        1,
        "elem_ptr_i8 bounds check should still be shared across barrier:\n{barrier_ir}"
    );

    let store_ir = run_hazard(Hazard::UavStore);
    assert_eq!(
        store_ir.matches("load float, ptr addrspace(1)").count(),
        2,
        "UAV store must prevent value coalescing:\n{store_ir}"
    );
    assert!(
        !store_ir.contains("load <2 x i32>") && !store_ir.contains("load <4 x i32>"),
        "{store_ir}"
    );
    assert!(!store_ir.contains("!invariant.load"), "{store_ir}");
}

#[test]
fn metal32_non_fetch_u64_buffer_umin_umax_avoids_atomic64_locks() {
    use crate::abi::SM50_SHADER_METAL_310;

    let run =
        |metal_version: u32, kind: u32, op_code: u32, use_result: bool| -> Result<String, Error> {
            let cx = Context::new();
            let m = module::initialize(&cx, c"atomic64_u64.air");
            let tcx = cx.tcx();
            let types = AirTypes::new(tcx);
            let bool_ty = tcx.int(1);
            let byte_ty = tcx.int(8);
            let int_ty = tcx.int(32);
            let i64_ty = tcx.int(64);
            let handle_ty = tcx.ptr(byte_ty, 0);
            let buf_ptr_ty = tcx.ptr(int_ty, DEVICE);

            let function = ok(m.add_function(
                b"main",
                tcx.function(
                    tcx.void(),
                    &[buf_ptr_ty, i64_ty, int_ty, i64_ty, tcx.ptr(i64_ty, DEVICE)],
                    false,
                ),
            ));
            let entry_bb = function.append_block(&cx, c"entry").unwrap();
            let b = Builder::new(&cx);
            b.position_at_end(entry_bb);
            let air = AirBuilder::new(&b, &m, &types, 0);

            let buf_ptr = function.param(tcx, 0).unwrap();
            let buf_meta = function.param(tcx, 1).unwrap();
            let idx = function.param(tcx, 2).unwrap();
            let val = function.param(tcx, 3).unwrap();
            let out_ptr = function.param(tcx, 4).unwrap();
            let bindings = StubBindings {
                buf: Some(buf_ptr),
                buf_meta: Some(buf_meta),
                ..StubBindings::default()
            };

            let create_handle = declare_dx_op(
                &m,
                b"dx.op.createHandle",
                handle_ty,
                &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
            );
            let h = b.call(
                create_handle,
                &[
                    cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
                    cx.const_int(byte_ty, u64::from(resource_class::UAV), false),
                    cx.const_int(int_ty, 0, false),
                    cx.const_int(int_ty, 0, false),
                    cx.const_int(bool_ty, 0, false),
                ],
            );
            let atomic_fn = declare_dx_op(
                &m,
                b"dx.op.atomicBinOp.i64",
                i64_ty,
                &[int_ty, handle_ty, int_ty, int_ty, int_ty, int_ty, i64_ty],
            );
            let call0 = b.call(
                atomic_fn,
                &[
                    cx.const_int(int_ty, u64::from(op::ATOMIC_BIN_OP), false),
                    h,
                    cx.const_int(int_ty, u64::from(op_code), false),
                    idx,
                    cx.undef(int_ty),
                    cx.undef(int_ty),
                    val,
                ],
            );
            let call1 = b.call(
                atomic_fn,
                &[
                    cx.const_int(int_ty, u64::from(op::ATOMIC_BIN_OP), false),
                    h,
                    cx.const_int(int_ty, 6, false),
                    idx,
                    cx.undef(int_ty),
                    cx.undef(int_ty),
                    val,
                ],
            );
            if use_result {
                b.aligned_store(call0, out_ptr, 8);
            }
            b.ret_void();

            let mut entry = make_entry();
            entry.kind = kind;
            entry.resources.clear();
            entry.resources.push(Resource {
                id: 0,
                cls: resource_class::UAV,
                kind: resource_kind::RAW_BUFFER,
                space: 0,
                lower_bound: 0,
                size: 1,
                element_type: 0,
                stride: 0,
                cbuffer_size: 0,
                flags: ResourceFlags::NONE,
                heap_props: [0; 2],
            });
            let shader = make_shader(entry);
            let res = Resources::default();
            let conv = Converter {
                air: &air,
                ir: &b,
                function,
                binding: &bindings,
                res: &res,
                types: &types,
                pso_sample_mask: u32::MAX,
                shader_type: kind,
                metal_version,
                geometry: None,
            };
            let lowering = Lowering {
                conv: &conv,
                dxil: &shader,
                io: &shader.io,
                lane_index_arg: shader.lane_index_arg,
                lane_count_arg: shader.lane_count_arg,
                entry: &shader.entry,
                vertex_outputs: None,
                uav_fences: None,
                position_slice: None,
                live_vertex_outputs: [u32::MAX; 4],
                dead_ps_targets: 0,
                caches: LowerCaches::default(),
            };
            for call in [call0, call1] {
                // SAFETY: each call is live in `function` and is not reused after `lower`.
                unsafe { lowering.lower(call) }?;
            }
            // SAFETY: `function` is live and handle calls are unused after lowering.
            unsafe { Lowering::cleanup(function.val().raw()) };
            assert_module_verified(&m);
            Ok(String::from_utf8(m.print()).unwrap())
        };

    let cs_ir = ok(run(SM50_SHADER_METAL_320, shader_kind::COMPUTE, 7, false));
    assert!(
        cs_ir.contains("call void @air.atomic.global.max.u.i64(ptr addrspace(1)"),
        "{cs_ir}"
    );
    assert!(
        cs_ir.contains("call void @air.atomic.global.min.u.i64(ptr addrspace(1)"),
        "{cs_ir}"
    );
    assert!(cs_ir.contains("i32 0, i32 2, i32 0, i1 true)"), "{cs_ir}");
    assert!(!cs_ir.contains("cmpxchg"), "{cs_ir}");

    let ps_ir = ok(run(SM50_SHADER_METAL_320, shader_kind::PIXEL, 7, false));
    assert!(
        ps_ir.contains("call void @air.atomic.global.max.u.i64(ptr addrspace(1)"),
        "{ps_ir}"
    );
    assert_eq!(
        ps_ir
            .matches("call i1 @air.simd_is_helper_thread()")
            .count(),
        1,
        "dominator cache must reuse helper_thread across sibling atomics:\n{ps_ir}"
    );

    assert!(run(SM50_SHADER_METAL_310, shader_kind::COMPUTE, 7, false).is_err());
    assert!(run(SM50_SHADER_METAL_320, shader_kind::COMPUTE, 7, true).is_err());
    assert!(run(SM50_SHADER_METAL_320, shader_kind::COMPUTE, 0, false).is_err());
}

#[test]
fn root_srv_structured_buffer_loads_coalesce_with_invariant_and_no_bounds() {
    assert!(module::wave3_opt_enabled());

    let cx = Context::new();
    let module = module::initialize(&cx, c"root_struct_coalesce.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let float_ty = tcx.float();
    let buf_ptr_ty = tcx.ptr(float_ty, 1);

    let function = ok(module.add_function(
        b"main",
        tcx.function(
            tcx.void(),
            &[buf_ptr_ty, int_ty, tcx.ptr(float_ty, 1)],
            false,
        ),
    ));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let builder = Builder::new(&cx);
    builder.position_at_end(entry_bb);
    let air = AirBuilder::new(&builder, &module, &types, 0);
    let idx = function.param(tcx, 1).unwrap();
    let out_ptr = function.param(tcx, 2).unwrap();

    let bindings = StubBindings {
        buf: Some(function.param(tcx, 0).unwrap()),
        buf_meta: Some(cx.const_int(long_ty, 0xffff_ffff, false)),
        ..StubBindings::default()
    };
    let create_handle = declare_dx_op(
        &module,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let srv_h = builder.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );
    let f32_resret = tcx.literal_struct(&[float_ty, float_ty, float_ty, float_ty, int_ty], false);
    let float_raw_op = declare_dx_op(
        &module,
        b"dx.op.rawBufferLoad.f32",
        f32_resret,
        &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
    );

    let mut calls = Vec::new();
    let mut acc = cx.const_real(float_ty, 0.0);
    for (eoff, mask) in [(0_u64, 0b0111_u64), (12_u64, 0b0001_u64)] {
        let call = builder.call(
            float_raw_op,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                srv_h,
                idx,
                cx.const_int(int_ty, eoff, false),
                cx.const_int(byte_ty, mask, false),
                cx.const_int(int_ty, 4, false),
            ],
        );
        for comp in 0..4_u32 {
            if (mask & (1 << comp)) != 0 {
                acc = builder.fadd(acc, builder.extract_value(call, comp));
            }
        }
        calls.push(call);
    }
    builder.aligned_store(acc, out_ptr, 4);
    builder.ret_void();

    let mut entry = make_entry();
    entry.resources.push(Resource {
        id: 0,
        cls: resource_class::SRV,
        kind: resource_kind::STRUCTURED_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: 0,
        stride: 16,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    });
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &builder,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for call in calls {
        // SAFETY: each call is live in `function` and is not reused after `lower`.
        ok(unsafe { lowering.lower(call) });
    }
    // SAFETY: `function` is live and handle calls are unused after lowering.
    unsafe { Lowering::cleanup(function.val().raw()) };
    assert_module_verified(&module);
    let ir = String::from_utf8(module.print()).unwrap();

    assert_eq!(
        ir.matches("load <4 x i32>, ptr addrspace(1)").count(),
        1,
        "expected Root SRV StructuredBuffer loads to coalesce into one <4 x i32>:\n{ir}"
    );
    assert!(
        ir.lines().any(
            |l| l.contains("load <4 x i32>, ptr addrspace(1)") && l.contains("!invariant.load")
        ),
        "expected !invariant.load on coalesced Root SRV StructuredBuffer load:\n{ir}"
    );
    assert!(!ir.contains("icmp"), "unexpected bounds icmp:\n{ir}");
    assert!(!ir.contains("select"), "unexpected bounds select:\n{ir}");
}

#[test]
fn typed_buffer_address_handles_const_metadata_atomics_and_get_dimensions() {
    use crate::air::builder::MemoryAccess;

    #[derive(Default)]
    struct TypedBindings<'cx> {
        srv: Option<(Val<'cx>, Val<'cx>)>,
        uav: Option<(Val<'cx>, Val<'cx>)>,
    }

    impl<'cx> BindingMap<'cx> for TypedBindings<'cx> {
        fn constant_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<ConstantBufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn sampler(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<SamplerDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn srv_texture(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
            Ok(self.srv.map(|(handle, metadata)| TextureDescriptor {
                handle,
                metadata,
                global_coherent: false,
                kind: Kind::TextureBuffer,
                kind_logical: Kind::TextureBuffer,
                memory_access: MemoryAccess::Read,
                sample_type: SampleType::Float,
                buffer_address: None,
            }))
        }

        fn uav_texture(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
            Ok(self.uav.map(|(handle, metadata)| TextureDescriptor {
                handle,
                metadata,
                global_coherent: false,
                kind: Kind::TextureBuffer,
                kind_logical: Kind::TextureBuffer,
                memory_access: MemoryAccess::ReadWrite,
                sample_type: SampleType::Uint,
                buffer_address: None,
            }))
        }

        fn srv_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn uav_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
            Ok(None)
        }

        fn uav_counter(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<CounterDescriptor<'cx>>, Error> {
            Ok(None)
        }
    }

    let run_const_srv = |meta_bits: u64, with_get_dims: bool| -> String {
        let cx = Context::new();
        let m = module::initialize(&cx, c"tbuf_const.air");
        let tcx = cx.tcx();
        let types = AirTypes::new(tcx);
        let handle_ty = tcx.ptr(tcx.int(8), 0);
        let byte_ty = tcx.int(8);
        let bool_ty = tcx.int(1);
        let int_ty = tcx.int(32);
        let long_ty = tcx.int(64);
        let float_ty = tcx.float();
        let tex_ty = tcx.ptr(tcx.named_struct(c"struct._texture_buffer_1d_t"), 1);
        let resret_f32 =
            tcx.literal_struct(&[float_ty, float_ty, float_ty, float_ty, int_ty], false);
        let dims_ty = tcx.literal_struct(&[int_ty, int_ty, int_ty, int_ty], false);

        let fn_ty = tcx.function(
            tcx.void(),
            &[tex_ty, int_ty, tcx.ptr(float_ty, 1), tcx.ptr(int_ty, 1)],
            false,
        );
        let function = ok(m.add_function(b"main", fn_ty));
        let bb = function.append_block(&cx, c"entry").unwrap();
        let b = Builder::new(&cx);
        b.position_at_end(bb);
        let air = AirBuilder::new(&b, &m, &types, 0);

        let bindings = TypedBindings {
            srv: Some((
                function.param(tcx, 0).unwrap(),
                cx.const_int(long_ty, meta_bits, false),
            )),
            uav: None,
        };
        let idx = function.param(tcx, 1).unwrap();
        let out_f = function.param(tcx, 2).unwrap();
        let out_i = function.param(tcx, 3).unwrap();

        let create_handle = declare_dx_op(
            &m,
            b"dx.op.createHandle",
            handle_ty,
            &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
        );
        let h = b.call(
            create_handle,
            &[
                cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
                cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(bool_ty, 0, false),
            ],
        );
        let load_fn = declare_dx_op(
            &m,
            b"dx.op.bufferLoad.f32",
            resret_f32,
            &[int_ty, handle_ty, int_ty, int_ty],
        );
        let load_call = b.call(
            load_fn,
            &[
                cx.const_int(int_ty, u64::from(op::BUFFER_LOAD), false),
                h,
                idx,
                cx.undef(int_ty),
            ],
        );
        b.aligned_store(b.extract_value(load_call, 0), out_f, 4);

        let mut calls = vec![load_call];
        if with_get_dims {
            let dims_fn = declare_dx_op(
                &m,
                b"dx.op.getDimensions",
                dims_ty,
                &[int_ty, handle_ty, int_ty],
            );
            let dims_call = b.call(
                dims_fn,
                &[
                    cx.const_int(int_ty, u64::from(op::GET_DIMENSIONS), false),
                    h,
                    cx.undef(int_ty),
                ],
            );
            b.aligned_store(b.extract_value(dims_call, 0), out_i, 4);
            calls.push(dims_call);
        }
        b.ret_void();

        let mut entry = make_entry();
        entry.resources = vec![Resource {
            id: 0,
            cls: resource_class::SRV,
            kind: resource_kind::TYPED_BUFFER,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: component_type::F32,
            stride: 0,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        }];
        let shader = make_shader(entry);
        let res = Resources::default();
        let conv = Converter {
            air: &air,
            ir: &b,
            function,
            binding: &bindings,
            res: &res,
            types: &types,
            pso_sample_mask: u32::MAX,
            shader_type: 5,
            metal_version: SM50_SHADER_METAL_320,
            geometry: None,
        };
        let lowering = Lowering {
            conv: &conv,
            dxil: &shader,
            io: &shader.io,
            lane_index_arg: shader.lane_index_arg,
            lane_count_arg: shader.lane_count_arg,
            entry: &shader.entry,
            vertex_outputs: None,
            uav_fences: None,
            position_slice: None,
            live_vertex_outputs: [u32::MAX; 4],
            dead_ps_targets: 0,
            caches: LowerCaches::default(),
        };
        for c in calls {
            // SAFETY: live call in `function`.
            ok(unsafe { lowering.lower(c) });
        }
        // SAFETY: `function` is live.
        unsafe { Lowering::cleanup(function.val().raw()) };
        String::from_utf8(m.print()).unwrap()
    };

    // 1. Constant metadata (`element_count == 64`, `first_element == 0`) unpacks high=64, low=0,
    //    emits `icmp uge + select -1` bounds guard, and `GetDimensions` reads high32 = 64.
    let zero_off = run_const_srv(64_u64 << 32, true);
    assert!(!zero_off.contains("air.add_sat"), "{zero_off}");
    assert!(zero_off.contains("icmp uge i32 %1, 64"), "{zero_off}");
    assert!(zero_off.contains("add i32 %1, 0"), "{zero_off}");
    assert!(zero_off.contains("select i1 "), "{zero_off}");
    assert!(zero_off.contains(", i32 -1, i32 "), "{zero_off}");
    assert!(
        zero_off.contains(
            "call { <4 x float>, i8 } @air.read_texture_buffer_1d.v4f32(ptr addrspace(1) %0, i32 "
        ),
        "{zero_off}"
    );
    assert!(
        zero_off.contains("{ i32 64, i32 0, i32 0, i32 0 }"),
        "GetDimensions must still read element_count=64 from high32:\n{zero_off}"
    );

    // 2. Nonzero `first_element` adds offset before selecting `-1` on `icmp uge index, count`.
    let rem2_const = run_const_srv((10_u64 << 32) | 2, false);
    assert!(!rem2_const.contains("air.add_sat"), "{rem2_const}");
    assert!(rem2_const.contains("icmp uge i32 %1, 10"), "{rem2_const}");
    assert!(rem2_const.contains("add i32 %1, 2"), "{rem2_const}");

    // 3. Atomics (`ATOMIC_BIN_OP` + `ATOMIC_COMPARE_EXCHANGE`) on `TYPED_BUFFER` use
    //    `icmp uge + add + select -1` and `GetDimensions` unpacks `high32`.
    let cx = Context::new();
    let m = module::initialize(&cx, c"tbuf_atomic.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let handle_ty = tcx.ptr(tcx.int(8), 0);
    let byte_ty = tcx.int(8);
    let bool_ty = tcx.int(1);
    let int_ty = tcx.int(32);
    let long_ty = tcx.int(64);
    let tex_ty = tcx.ptr(tcx.named_struct(c"struct._texture_buffer_1d_t"), 1);
    let dims_ty = tcx.literal_struct(&[int_ty, int_ty, int_ty, int_ty], false);

    let fn_ty = tcx.function(
        tcx.void(),
        &[tex_ty, long_ty, int_ty, tcx.ptr(int_ty, 1)],
        false,
    );
    let function = ok(m.add_function(b"main", fn_ty));
    let bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(bb);
    let air = AirBuilder::new(&b, &m, &types, 0);
    let bindings = TypedBindings {
        srv: None,
        uav: Some((
            function.param(tcx, 0).unwrap(),
            function.param(tcx, 1).unwrap(),
        )),
    };
    let idx = function.param(tcx, 2).unwrap();
    let out_ptr = function.param(tcx, 3).unwrap();
    let create_handle = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let uav_h = b.call(
        create_handle,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::UAV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );
    let abin = declare_dx_op(
        &m,
        b"dx.op.atomicBinOp.i32",
        int_ty,
        &[int_ty, handle_ty, int_ty, int_ty, int_ty, int_ty, int_ty],
    );
    let acas = declare_dx_op(
        &m,
        b"dx.op.atomicCompareExchange.i32",
        int_ty,
        &[int_ty, handle_ty, int_ty, int_ty, int_ty, int_ty, int_ty],
    );
    let dims_fn = declare_dx_op(
        &m,
        b"dx.op.getDimensions",
        dims_ty,
        &[int_ty, handle_ty, int_ty],
    );
    let c_abin = b.call(
        abin,
        &[
            cx.const_int(int_ty, u64::from(op::ATOMIC_BIN_OP), false),
            uav_h,
            cx.const_int(int_ty, 0, false),
            idx,
            cx.undef(int_ty),
            cx.undef(int_ty),
            cx.const_int(int_ty, 1, false),
        ],
    );
    let c_acas = b.call(
        acas,
        &[
            cx.const_int(int_ty, u64::from(op::ATOMIC_COMPARE_EXCHANGE), false),
            uav_h,
            idx,
            cx.undef(int_ty),
            cx.undef(int_ty),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 2, false),
        ],
    );
    let c_dims = b.call(
        dims_fn,
        &[
            cx.const_int(int_ty, u64::from(op::GET_DIMENSIONS), false),
            uav_h,
            cx.undef(int_ty),
        ],
    );
    let sum = b.add(b.add(c_abin, c_acas), b.extract_value(c_dims, 0));
    b.aligned_store(sum, out_ptr, 4);
    b.ret_void();

    let mut entry = make_entry();
    entry.resources = vec![Resource {
        id: 0,
        cls: resource_class::UAV,
        kind: resource_kind::TYPED_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: component_type::U32,
        stride: 0,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    }];
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for c in [c_abin, c_acas, c_dims] {
        // SAFETY: live call in `function`.
        ok(unsafe { lowering.lower(c) });
    }
    // SAFETY: `function` is live.
    unsafe { Lowering::cleanup(function.val().raw()) };
    let atomic_ir = String::from_utf8(m.print()).unwrap();
    assert!(!atomic_ir.contains("air.add_sat"), "{atomic_ir}");
    assert_eq!(atomic_ir.matches("icmp uge i32 ").count(), 2, "{atomic_ir}");
    assert_eq!(atomic_ir.matches("select i1 ").count(), 2, "{atomic_ir}");
    assert!(
        atomic_ir.contains("lshr i64 %1, 32"),
        "expected GetDimensions to still read high32:\n{atomic_ir}"
    );
}

#[test]
fn srv_structured_load_stays_invariant_when_writes_uav_without_buffer_uav() {
    let run = |writes_buffer_uav: bool| -> String {
        let cx = Context::new();
        let m = module::initialize(&cx, c"cs_srv_invariant.air");
        let tcx = cx.tcx();
        let types = AirTypes::new(tcx);
        let (bool_ty, byte_ty, int_ty, long_ty) =
            (tcx.int(1), tcx.int(8), tcx.int(32), tcx.int(64));
        let handle_ty = tcx.ptr(byte_ty, 0);
        let buf_ptr_ty = tcx.ptr(byte_ty, 1);
        let resret = tcx.literal_struct(&[int_ty, int_ty, int_ty, int_ty, int_ty], false);

        let fn_ty = tcx.function(
            tcx.void(),
            &[buf_ptr_ty, long_ty, int_ty, tcx.ptr(int_ty, 1)],
            false,
        );
        let function = ok(m.add_function(b"main", fn_ty));
        let bb = function.append_block(&cx, c"entry").unwrap();
        let b = Builder::new(&cx);
        b.position_at_end(bb);
        let air = AirBuilder::new(&b, &m, &types, 0);
        let bindings = StubBindings {
            buf: Some(function.param(tcx, 0).unwrap()),
            buf_meta: Some(function.param(tcx, 1).unwrap()),
            ..StubBindings::default()
        };

        let ch_fn = declare_dx_op(
            &m,
            b"dx.op.createHandle",
            handle_ty,
            &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
        );
        let bl_fn = declare_dx_op(
            &m,
            b"dx.op.rawBufferLoad.i32",
            resret,
            &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
        );
        let handle = b.call(
            ch_fn,
            &[
                cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
                cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(int_ty, 0, false),
                cx.const_int(bool_ty, 0, false),
            ],
        );
        let idx = function.param(tcx, 2).unwrap();
        let out_ptr = function.param(tcx, 3).unwrap();
        let c = b.call(
            bl_fn,
            &[
                cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
                handle,
                idx,
                cx.const_int(int_ty, 0, false),
                cx.const_int(byte_ty, 0x1, false),
                cx.const_int(int_ty, 4, false),
            ],
        );
        let v = b.extract_value(c, 0);
        b.aligned_store(v, out_ptr, 4);
        b.ret_void();

        let mut entry = make_entry();
        entry.resources = vec![Resource {
            id: 0,
            cls: resource_class::SRV,
            kind: resource_kind::STRUCTURED_BUFFER,
            space: 0,
            lower_bound: 0,
            size: 1,
            element_type: 0,
            stride: 16,
            cbuffer_size: 0,
            flags: ResourceFlags::NONE,
            heap_props: [0; 2],
        }];
        let mut shader = make_shader(entry);
        shader.writes_uav = true;
        shader.writes_buffer_uav = writes_buffer_uav;
        let res = Resources::default();
        let conv = Converter {
            air: &air,
            ir: &b,
            function,
            binding: &bindings,
            res: &res,
            types: &types,
            pso_sample_mask: u32::MAX,
            shader_type: 5,
            metal_version: SM50_SHADER_METAL_320,
            geometry: None,
        };
        let lowering = Lowering {
            conv: &conv,
            dxil: &shader,
            io: &shader.io,
            lane_index_arg: shader.lane_index_arg,
            lane_count_arg: shader.lane_count_arg,
            entry: &shader.entry,
            vertex_outputs: None,
            uav_fences: None,
            position_slice: None,
            live_vertex_outputs: [u32::MAX; 4],
            dead_ps_targets: 0,
            caches: LowerCaches::default(),
        };
        // SAFETY: `c` is a live call in `function`.
        ok(unsafe { lowering.lower(c) });
        // SAFETY: `function` is live.
        unsafe { Lowering::cleanup(function.val().raw()) };
        assert_module_verified(&m);
        String::from_utf8(m.print()).unwrap()
    };

    let rw_tex_cs = run(false);
    assert!(
        rw_tex_cs.contains("!invariant.load"),
        "CS writing only RWTexture/TYPED_BUFFER must mark SRV loads !invariant.load:\n{rw_tex_cs}"
    );
    let rw_buf_cs = run(true);
    assert!(
        !rw_buf_cs.contains("!invariant.load"),
        "CS with writes_buffer_uav must NOT mark SRV loads !invariant.load:\n{rw_buf_cs}"
    );
}

#[test]
fn typed_buffer_same_base_shares_single_bounds_check_and_hoists_first_elem() {
    use crate::air::builder::MemoryAccess;

    struct TypedSrvBindings<'cx> {
        handle: Val<'cx>,
        meta: Val<'cx>,
    }

    impl<'cx> BindingMap<'cx> for TypedSrvBindings<'cx> {
        fn constant_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<ConstantBufferDescriptor<'cx>>, Error> {
            Ok(None)
        }
        fn sampler(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<SamplerDescriptor<'cx>>, Error> {
            Ok(None)
        }
        fn srv_texture(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
            Ok(Some(TextureDescriptor {
                handle: self.handle,
                metadata: self.meta,
                global_coherent: false,
                kind: Kind::TextureBuffer,
                kind_logical: Kind::TextureBuffer,
                memory_access: MemoryAccess::Read,
                sample_type: SampleType::Float,
                buffer_address: None,
            }))
        }
        fn uav_texture(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
            Ok(None)
        }
        fn srv_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
            Ok(None)
        }
        fn uav_buffer(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<BufferDescriptor<'cx>>, Error> {
            Ok(None)
        }
        fn uav_counter(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<CounterDescriptor<'cx>>, Error> {
            Ok(None)
        }
    }

    let cx = Context::new();
    let m = module::initialize(&cx, c"tbuf_group.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let (bool_ty, byte_ty, int_ty, long_ty) = (tcx.int(1), tcx.int(8), tcx.int(32), tcx.int(64));
    let float_ty = tcx.float();
    let handle_ty = tcx.ptr(byte_ty, 0);
    let tex_ty = tcx.ptr(tcx.named_struct(c"struct._texture_buffer_1d_t"), 1);
    let resret = tcx.literal_struct(&[float_ty, float_ty, float_ty, float_ty, int_ty], false);

    let fn_ty = tcx.function(
        tcx.void(),
        &[tex_ty, long_ty, int_ty, tcx.ptr(float_ty, 1)],
        false,
    );
    let function = ok(m.add_function(b"main", fn_ty));
    let bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(bb);
    let air = AirBuilder::new(&b, &m, &types, 0);
    let bindings = TypedSrvBindings {
        handle: function.param(tcx, 0).unwrap(),
        meta: function.param(tcx, 1).unwrap(),
    };
    let i = function.param(tcx, 2).unwrap();
    let out_ptr = function.param(tcx, 3).unwrap();

    let ch_fn = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let bl_fn = declare_dx_op(
        &m,
        b"dx.op.bufferLoad.f32",
        resret,
        &[int_ty, handle_ty, int_ty, int_ty],
    );
    let bar_fn = declare_dx_op(&m, b"dx.op.barrier", tcx.void(), &[int_ty, int_ty]);
    let srv_h = b.call(
        ch_fn,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );
    let base = b.shl(i, cx.const_int(int_ty, 2, false));
    let off1 = b.or(base, cx.const_int(int_ty, 1, false));
    let off2 = b.or(base, cx.const_int(int_ty, 2, false));
    let undef = cx.undef(int_ty);

    let c0 = b.call(
        bl_fn,
        &[
            cx.const_int(int_ty, u64::from(op::BUFFER_LOAD), false),
            srv_h,
            base,
            undef,
        ],
    );
    let c1 = b.call(
        bl_fn,
        &[
            cx.const_int(int_ty, u64::from(op::BUFFER_LOAD), false),
            srv_h,
            off1,
            undef,
        ],
    );
    let c2 = b.call(
        bl_fn,
        &[
            cx.const_int(int_ty, u64::from(op::BUFFER_LOAD), false),
            srv_h,
            off2,
            undef,
        ],
    );
    let cbar = b.call(
        bar_fn,
        &[
            cx.const_int(int_ty, u64::from(op::BARRIER), false),
            cx.const_int(int_ty, 1, false),
        ],
    );
    let c3 = b.call(
        bl_fn,
        &[
            cx.const_int(int_ty, u64::from(op::BUFFER_LOAD), false),
            srv_h,
            base,
            undef,
        ],
    );

    let s01 = b.fadd(b.extract_value(c0, 0), b.extract_value(c1, 0));
    let s23 = b.fadd(b.extract_value(c2, 0), b.extract_value(c3, 0));
    b.aligned_store(b.fadd(s01, s23), out_ptr, 4);
    b.ret_void();

    let mut entry = make_entry();
    entry.resources = vec![Resource {
        id: 0,
        cls: resource_class::SRV,
        kind: resource_kind::TYPED_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: component_type::F32,
        stride: 0,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    }];
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for c in [c0, c1, c2, cbar, c3] {
        // SAFETY: live call in `function`.
        ok(unsafe { lowering.lower(c) });
    }
    // SAFETY: `function` is live.
    unsafe { Lowering::cleanup(function.val().raw()) };
    assert_module_verified(&m);
    let ir = String::from_utf8(m.print()).unwrap();
    assert!(ir.contains("llvm.usub.sat.i32"), "{ir}");
    assert_eq!(
        ir.matches("icmp ult i32 ").count(),
        1,
        "group uses 1 icmp ult:\n{ir}"
    );
    assert_eq!(
        ir.matches("icmp uge i32 ").count(),
        1,
        "post-barrier uses 1 standalone icmp:\n{ir}"
    );
    assert!(
        ir.contains(", i32 -3"),
        "sentinel for k_max=2 must be -3:\n{ir}"
    );
    assert_eq!(
        ir.matches("select i1 ").count(),
        2,
        "1 shared select for group + 1 standalone post-barrier select:\n{ir}"
    );
    assert_eq!(
        ir.matches("call { <4 x float>, i8 } @air.read_texture_buffer_1d.v4f32")
            .count(),
        4,
        "{ir}"
    );
    assert_eq!(
        ir.matches("add i32 %4, %7").count(),
        1,
        "first_elem add must be hoisted/cached once across all loads:\n{ir}"
    );
}

#[test]
fn raw_buffer_shared_bounds_respects_barrier_and_disjoint_or() {
    let cx = Context::new();
    let m = module::initialize(&cx, c"raw_or_barrier.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let (bool_ty, byte_ty, int_ty, long_ty) = (tcx.int(1), tcx.int(8), tcx.int(32), tcx.int(64));
    let float_ty = tcx.float();
    let handle_ty = tcx.ptr(byte_ty, 0);
    let buf_ptr_ty = tcx.ptr(byte_ty, 1);
    let resret = tcx.literal_struct(&[float_ty, float_ty, float_ty, float_ty, int_ty], false);

    let fn_ty = tcx.function(
        tcx.void(),
        &[buf_ptr_ty, long_ty, int_ty, tcx.ptr(float_ty, 1)],
        false,
    );
    let function = ok(m.add_function(b"main", fn_ty));
    let bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(bb);
    let air = AirBuilder::new(&b, &m, &types, 0);
    let bindings = StubBindings {
        buf: Some(function.param(tcx, 0).unwrap()),
        buf_meta: Some(function.param(tcx, 1).unwrap()),
        ..StubBindings::default()
    };
    let idx = function.param(tcx, 2).unwrap();
    let out_ptr = function.param(tcx, 3).unwrap();

    let ch_fn = declare_dx_op(
        &m,
        b"dx.op.createHandle",
        handle_ty,
        &[int_ty, byte_ty, int_ty, int_ty, bool_ty],
    );
    let rl_fn = declare_dx_op(
        &m,
        b"dx.op.rawBufferLoad.f32",
        resret,
        &[int_ty, handle_ty, int_ty, int_ty, byte_ty, int_ty],
    );
    let bar_fn = declare_dx_op(&m, b"dx.op.barrier", tcx.void(), &[int_ty, int_ty]);
    let srv_h = b.call(
        ch_fn,
        &[
            cx.const_int(int_ty, u64::from(op::CREATE_HANDLE), false),
            cx.const_int(byte_ty, u64::from(resource_class::SRV), false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(int_ty, 0, false),
            cx.const_int(bool_ty, 0, false),
        ],
    );
    let base = b.shl(idx, cx.const_int(int_ty, 6, false));
    let off16 = b.or(base, cx.const_int(int_ty, 16, false));
    let off32 = b.or(base, cx.const_int(int_ty, 32, false));
    let undef = cx.undef(int_ty);

    let c0 = b.call(
        rl_fn,
        &[
            cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
            srv_h,
            base,
            undef,
            cx.const_int(byte_ty, 0xf, false),
            cx.const_int(int_ty, 16, false),
        ],
    );
    let c1 = b.call(
        rl_fn,
        &[
            cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
            srv_h,
            off16,
            undef,
            cx.const_int(byte_ty, 0xf, false),
            cx.const_int(int_ty, 16, false),
        ],
    );
    let cbar = b.call(
        bar_fn,
        &[
            cx.const_int(int_ty, u64::from(op::BARRIER), false),
            cx.const_int(int_ty, 1, false),
        ],
    );
    let c2 = b.call(
        rl_fn,
        &[
            cx.const_int(int_ty, u64::from(op::RAW_BUFFER_LOAD), false),
            srv_h,
            off32,
            undef,
            cx.const_int(byte_ty, 0xf, false),
            cx.const_int(int_ty, 16, false),
        ],
    );
    let sum = b.fadd(
        b.fadd(b.extract_value(c0, 0), b.extract_value(c1, 0)),
        b.extract_value(c2, 0),
    );
    b.aligned_store(sum, out_ptr, 4);
    b.ret_void();

    let mut entry = make_entry();
    entry.resources = vec![Resource {
        id: 0,
        cls: resource_class::SRV,
        kind: resource_kind::RAW_BUFFER,
        space: 0,
        lower_bound: 0,
        size: 1,
        element_type: 0,
        stride: 0,
        cbuffer_size: 0,
        flags: ResourceFlags::NONE,
        heap_props: [0; 2],
    }];
    let shader = make_shader(entry);
    let res = Resources::default();
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: 5,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };
    let lowering = Lowering {
        conv: &conv,
        dxil: &shader,
        io: &shader.io,
        lane_index_arg: shader.lane_index_arg,
        lane_count_arg: shader.lane_count_arg,
        entry: &shader.entry,
        vertex_outputs: None,
        uav_fences: None,
        position_slice: None,
        live_vertex_outputs: [u32::MAX; 4],
        dead_ps_targets: 0,
        caches: LowerCaches::default(),
    };
    for c in [c0, c1, cbar, c2] {
        // SAFETY: live call in `function`.
        ok(unsafe { lowering.lower(c) });
    }
    // SAFETY: `function` is live.
    unsafe { Lowering::cleanup(function.val().raw()) };
    assert_module_verified(&m);
    let ir = String::from_utf8(m.print()).unwrap();
    assert_eq!(
        ir.matches("icmp uge i32 ").count(),
        2,
        "expected 1 shared check before barrier + 1 standalone check after barrier:\n{ir}"
    );
    assert!(
        !ir.contains("getelementptr i8, ptr addrspace(1) null"),
        "{ir}"
    );
}
