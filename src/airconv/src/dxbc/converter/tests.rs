use airconv_ir::ir::{
    NO_PHASE, OperandDataType, OperandIndex, SWIZZLE_IDENTITY, SrcOperand, SrcOperandCommon,
};

use super::*;
use crate::{
    abi::SM50_SHADER_METAL_320,
    air::ty::AirTypes,
    dxbc::resources::{RegisterFile, Resources},
    llvm::{Builder, Context},
    module,
};

struct NoBindings;

impl<'cx> BindingMap<'cx> for NoBindings {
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

fn ok<T>(result: Result<T, Error>) -> T {
    result.unwrap_or_else(|e| panic!("{}", String::from_utf8_lossy(e.text())))
}

#[test]
fn dynamic_control_point_input_and_output_lower_regid() {
    let cx = Context::new();
    let m = module::initialize(&cx, c"cp_index.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let fn_ty = tcx.function(tcx.void(), &[], false);
    let function = ok(m.add_function(b"main", fn_ty));
    let entry = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry);
    let air = AirBuilder::new(&b, &m, &types, 0);

    let cp_array_ty = tcx.array(tcx.array(types.int4, 4), 3);
    let in_alloca = b.alloca(cp_array_ty, c"in");
    let out_alloca = b.alloca(cp_array_ty, c"out");
    let tmp_alloca = b.alloca(tcx.array(types.int4, 2), c"tmp");
    let res = Resources {
        input: RegisterFile {
            ptr_int4: Some(in_alloca),
            ptr_float4: None,
        },
        output: RegisterFile {
            ptr_int4: Some(out_alloca),
            ptr_float4: None,
        },
        temp: RegisterFile {
            ptr_int4: Some(tmp_alloca),
            ptr_float4: None,
        },
        ..Resources::default()
    };

    let bindings = NoBindings;
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: program_type::HULL,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };

    let common = SrcOperandCommon {
        swizzle: SWIZZLE_IDENTITY,
        abs: false,
        neg: false,
        read_type: OperandDataType::Integer,
    };
    let dynamic_reg = OperandIndex::Temp {
        regid: 0,
        phase: NO_PHASE,
        component: 1,
        offset: 2,
    };
    let icp = ok(conv.load_operand(
        &SrcOperand::InputIcp {
            common: common.clone(),
            cpid: OperandIndex::Immediate(1),
            regid: dynamic_reg.clone(),
        },
        MASK_X,
    ));
    let ocp = ok(conv.load_operand(
        &SrcOperand::InputOcp {
            common,
            cpid: OperandIndex::Immediate(2),
            regid: dynamic_reg,
        },
        MASK_X,
    ));
    let _ = b.add(icp, ocp);
    b.ret_void();

    let text = String::from_utf8(m.print()).unwrap();
    assert!(text.contains("add i32 "), "{text}");
    assert!(
        text.contains("getelementptr [3 x [4 x <4 x i32>]], ptr %in, i32 0, i32 1, i32 "),
        "{text}"
    );
    assert!(
        text.contains("getelementptr [3 x [4 x <4 x i32>]], ptr %out, i32 0, i32 2, i32 "),
        "{text}"
    );
}

#[test]
fn store_uav_typed_texture_buffer_selects_all_ones_when_oob() {
    use airconv_ir::ir::{AtomicDstOperandUav, InstStoreUavTyped};

    struct UavTexBufBinding<'cx> {
        handle: Val<'cx>,
        metadata: Val<'cx>,
    }

    impl<'cx> BindingMap<'cx> for UavTexBufBinding<'cx> {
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
            Ok(None)
        }
        fn uav_texture(
            &self,
            _air: &AirBuilder<'_, 'cx>,
            _function: Func<'cx>,
            _range: u32,
            _index: Val<'cx>,
        ) -> Result<Option<TextureDescriptor<'cx>>, Error> {
            Ok(Some(TextureDescriptor {
                handle: self.handle,
                metadata: self.metadata,
                global_coherent: false,
                kind: Kind::TextureBuffer,
                kind_logical: Kind::TextureBuffer,
                memory_access: MemoryAccess::Write,
                sample_type: SampleType::Float,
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

    let cx = Context::new();
    let m = module::initialize(&cx, c"store_uav_tbuffer.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let fn_ty = tcx.function(tcx.void(), &[], false);
    let function = ok(m.add_function(b"main", fn_ty));
    let entry = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry);
    let air = AirBuilder::new(&b, &m, &types, 0);

    let tmp_alloca = b.alloca(tcx.array(types.int4, 2), c"tmp");
    let res = Resources {
        temp: RegisterFile {
            ptr_int4: Some(tmp_alloca),
            ptr_float4: None,
        },
        ..Resources::default()
    };

    let bindings = UavTexBufBinding {
        handle: cx.undef(air.texture_handle_type(crate::air::builder::TextureKind::TextureBuffer)),
        metadata: cx.const_int(tcx.int(64), (16_u64 << 32) | 4_u64, false),
    };
    let conv = Converter {
        air: &air,
        ir: &b,
        function,
        binding: &bindings,
        res: &res,
        types: &types,
        pso_sample_mask: u32::MAX,
        shader_type: program_type::COMPUTE,
        metal_version: SM50_SHADER_METAL_320,
        geometry: None,
    };

    let store = InstStoreUavTyped {
        dst: AtomicDstOperandUav {
            range_id: 0,
            index: OperandIndex::Immediate(0),
            mask: MASK_ALL,
        },
        src_address: SrcOperand::Temp {
            common: SrcOperandCommon {
                swizzle: SWIZZLE_IDENTITY,
                abs: false,
                neg: false,
                read_type: OperandDataType::Integer,
            },
            phase: NO_PHASE,
            regid: 0,
        },
        src: SrcOperand::Temp {
            common: SrcOperandCommon {
                swizzle: SWIZZLE_IDENTITY,
                abs: false,
                neg: false,
                read_type: OperandDataType::Float,
            },
            phase: NO_PHASE,
            regid: 1,
        },
    };
    ok(conv.store_uav_typed(&store));
    b.ret_void();

    let text = String::from_utf8(m.print()).unwrap();
    assert!(text.contains("icmp uge i32 "), "{text}");
    assert!(text.contains("add i32 "), "{text}");
    assert!(text.contains("select i1 "), "{text}");
    assert!(text.contains(", i32 -1, "), "{text}");
    assert!(
        text.contains("@air.write_texture_buffer_1d.v4f32("),
        "{text}"
    );
}

#[test]
fn vertex_pulling_caches_slot_entry_and_marks_invariant_load() {
    use airconv_ir::{binding::FunctionSignatureDesc, handlers::SignatureHandler};

    use crate::{
        abi::Sm50IaInputElement,
        air::signature::{Handles, create_function},
        dxbc::{
            replay::{InputLayout, Options, record},
            resources::setup_io_registers,
        },
    };

    let cx = Context::new();
    let m = module::initialize(&cx, c"vp_cache.air");
    let tcx = cx.tcx();
    let types = AirTypes::new(tcx);
    let elements = [
        Sm50IaInputElement {
            reg: 0,
            slot: 0,
            aligned_byte_offset: 0,
            format: 31, // MTLAttributeFormatFloat4
            bits: 0,
        },
        Sm50IaInputElement {
            reg: 1,
            slot: 0,
            aligned_byte_offset: 16,
            format: 31, // MTLAttributeFormatFloat4
            bits: 0,
        },
    ];
    let handlers = [
        SignatureHandler::VertexInput {
            reg: 0,
            mask: 0xf,
            component_type: 3, // COMPONENT_FLOAT
            name: "POSITION".into(),
        },
        SignatureHandler::VertexInput {
            reg: 1,
            mask: 0xf,
            component_type: 3,
            name: "TEXCOORD".into(),
        },
    ];
    let mut desc = FunctionSignatureDesc::default();
    let replay = ok(record(
        &handlers,
        &mut desc,
        &Options {
            ia_layout: Some(InputLayout {
                elements: &elements,
                slot_mask: 0b1,
            }),
            pixel: None,
            pull_mode_reg_mask: 0,
            skip_vertex_output: false,
            live_vertex_outputs: [u32::MAX; 4],
        },
    ));
    let io_handles = Handles::default();
    let (function, _entry) = ok(create_function(&m, &desc, b"vs_main", false, &io_handles));
    let entry_bb = function.append_block(&cx, c"entry").unwrap();
    let b = Builder::new(&cx);
    b.position_at_end(entry_bb);
    let air = AirBuilder::new(&b, &m, &types, 0).with_fragment(false);
    let mut res = Resources {
        vertex_id_with_base: Some(cx.const_int(types.int, 0, false)),
        ..Resources::default()
    };
    setup_io_registers(&mut res, &types, &b, 2, 0);
    ok(replay.prologue(&air, function, &mut res));
    b.ret_void();

    let ir = String::from_utf8(m.print()).unwrap();
    if module::wave3_opt_enabled() {
        assert_eq!(
            ir.matches("load ptr addrspace(1), ptr addrspace(2)")
                .count(),
            1,
            "expected single cached vertex buffer base_addr load for shared slot 0:\n{ir}"
        );
        assert_eq!(
            ir.matches("load i32, ptr addrspace(2)").count(),
            1,
            "expected single cached vertex buffer stride load for shared slot 0:\n{ir}"
        );
        assert_eq!(
            ir.matches("!invariant.load").count(),
            4,
            "expected !invariant.load on base_addr, stride, and two vertex element loads:\n{ir}"
        );
    }
}
