use super::*;
use crate::{
    ir::NO_PHASE,
    tokens::{Program, program_type, test_part},
};

/// `r0.xy` as a destination, `r1.yzwx`, `t2`, `s0`.
const DST_R0_XY: [u32; 2] = [0x0010_0032, 0];
const SRC_R1_YZWX: [u32; 2] = [0x0010_0396, 1];
const T2: [u32; 2] = [0x0010_7e46, 2];
const S0: [u32; 2] = [0x0010_600a, 0];

/// The one instruction of a compute program holding `opcode` and `operands`.
fn decode(opcode: u32, operands: &[u32], info: &mut ShaderInfo) -> Result<Instruction, Error> {
    let length = u32::try_from(operands.len() + 1).unwrap();
    let words = [&[opcode | (length << 24)][..], operands].concat();
    let part = test_part(program_type::COMPUTE, false, &words);
    let inst = Program::new(&part)
        .unwrap()
        .instructions()
        .next()
        .unwrap()?;
    read_instruction(&inst, info, NO_PHASE)
}

#[test]
fn unhandled_opcode_is_a_nop() {
    // `dadd`: the C++ prints "unhandled dxbc instruction 192" and moves on.
    let inst = tokens::Instruction {
        opcode: opcode::DADD,
        num_operands: 3,
        ..tokens::Instruction::default()
    };
    let mut info = ShaderInfo::default();
    assert_eq!(
        read_instruction(&inst, &mut info, NO_PHASE),
        Ok(Instruction::Nop)
    );
}

#[test]
fn temps_named_raise_the_temp_count() {
    let mut info = ShaderInfo::default();
    let src_r7 = [0x0010_0396, 7];
    decode(opcode::MOV, &[DST_R0_XY, src_r7].concat(), &mut info).unwrap();
    assert_eq!(info.temp_register_count, 8);
}

#[test]
fn sampling_records_the_view_and_its_operands() {
    let mut info = ShaderInfo::default();
    let inst = decode(
        opcode::SAMPLE,
        &[DST_R0_XY, SRC_R1_YZWX, T2, S0].concat(),
        &mut info,
    )
    .unwrap();
    let Instruction::Sample(sample) = inst else {
        panic!("{inst:?}");
    };
    assert_eq!(sample.src_resource.range_id, 2);
    assert_eq!(sample.src_resource.read_swizzle, SWIZZLE_IDENTITY);
    assert_eq!(
        sample.dst,
        DstOperand::Temp {
            common: DstOperandCommon {
                mask: 0b11,
                write_type: OperandDataType::Float,
            },
            regid: 0,
            phase: NO_PHASE,
        }
    );
    assert!(info.srv_map[&2].sampled);
}

#[test]
fn one_component_and_mask_mode_swizzles_return_identity() {
    // Non-four-component operands and mask-mode operands carry no source swizzle and return identity.
    let flat = Operand {
        ty: operand_type::INPUT_THREAD_ID_IN_GROUP_FLATTENED,
        num_components: operand::ONE_COMPONENT,
        ..Operand::default()
    };
    let src = read_src_operand(&flat, NO_PHASE, OperandDataType::Integer).unwrap();
    assert!(
        matches!(src, SrcOperand::Attribute { common, .. } if common.swizzle == SWIZZLE_IDENTITY)
    );
    // A four-component temp in mask mode also returns identity instead of reading mask bits.
    let masked = Operand {
        ty: operand_type::TEMP,
        num_components: operand::FOUR_COMPONENT,
        selection: operand::MASK_MODE,
        mask_or_swizzle: 0xf0,
        index_dimension: operand::INDEX_1D,
        ..Operand::default()
    };
    let src = read_src_operand(&masked, NO_PHASE, OperandDataType::Float).unwrap();
    assert!(matches!(src, SrcOperand::Temp { common, .. } if common.swizzle == SWIZZLE_IDENTITY));
    // Swizzle and select-1 modes on four-component operands preserve their swizzle.
    let swizzled = Operand {
        ty: operand_type::TEMP,
        num_components: operand::FOUR_COMPONENT,
        selection: operand::SWIZZLE_MODE,
        mask_or_swizzle: u32::from_le_bytes([3, 2, 1, 0]),
        index_dimension: operand::INDEX_1D,
        ..Operand::default()
    };
    let src = read_src_operand(&swizzled, NO_PHASE, OperandDataType::Float).unwrap();
    assert!(
        matches!(src, SrcOperand::Temp { common, .. } if common.swizzle == Swizzle([3, 2, 1, 0]))
    );
}

#[test]
fn operands_the_cxx_could_not_read_are_errors() {
    let mut info = ShaderInfo::default();
    // A resource as a `mov`'s destination: `readDstOperand` had no case and returned nothing.
    assert_eq!(
        decode(opcode::MOV, &[T2, SRC_R1_YZWX].concat(), &mut info),
        Err(UNEXPECTED_OPERAND)
    );
    // The rasterizer as a source: `readSrcOperand` asserted and fell off its end.
    let rasterizer = [0x0000_ee46];
    assert_eq!(
        decode(
            opcode::MOV,
            &[&DST_R0_XY[..], &rasterizer].concat(),
            &mut info
        ),
        Err(UNEXPECTED_OPERAND)
    );
    // A 64-bit immediate index.
    let x_imm64 = [0x0220_3e46, 0, 1, 0];
    assert_eq!(
        decode(opcode::MOV, &[&DST_R0_XY[..], &x_imm64].concat(), &mut info),
        Err(INDEX_64)
    );
}

#[test]
fn dynamic_control_point_input_and_output_decode_regid() {
    let make_op = |ty| Operand {
        ty,
        num_components: operand::FOUR_COMPONENT,
        selection: operand::SWIZZLE_MODE,
        index_dimension: operand::INDEX_2D,
        index_type: [operand::INDEX_IMMEDIATE32, operand::INDEX_RELATIVE, 0],
        index: [
            tokens::Index {
                reg: 2,
                ..tokens::Index::default()
            },
            tokens::Index {
                rel_type: operand_type::TEMP,
                rel_index: 0,
                rel_component: 1,
                ..tokens::Index::default()
            },
            tokens::Index::default(),
        ],
        ..Operand::default()
    };
    let expected_cpid = OperandIndex::Immediate(2);
    let expected_regid = OperandIndex::Temp {
        regid: 0,
        phase: NO_PHASE,
        component: 1,
        offset: 0,
    };
    let icp = read_src_operand(
        &make_op(operand_type::INPUT_CONTROL_POINT),
        NO_PHASE,
        OperandDataType::Float,
    )
    .unwrap();
    assert!(matches!(
        icp,
        SrcOperand::InputIcp { cpid, regid, .. }
            if cpid == expected_cpid && regid == expected_regid
    ));
    let ocp = read_src_operand(
        &make_op(operand_type::OUTPUT_CONTROL_POINT),
        NO_PHASE,
        OperandDataType::Float,
    )
    .unwrap();
    assert!(matches!(
        ocp,
        SrcOperand::InputOcp { cpid, regid, .. }
            if cpid == expected_cpid && regid == expected_regid
    ));
    let input_2d = read_src_operand(
        &make_op(operand_type::INPUT),
        NO_PHASE,
        OperandDataType::Float,
    )
    .unwrap();
    assert!(matches!(
        input_2d,
        SrcOperand::InputIcp { cpid, regid, .. }
            if cpid == expected_cpid && regid == expected_regid
    ));
}
