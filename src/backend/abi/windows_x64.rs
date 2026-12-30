//! Windows x64 (MSVC) C ABI.

use cranelift_codegen::ir::types as ir_types;
use cranelift_codegen::ir::{self, AbiParam, InstBuilder, MemFlagsData, Value};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::FunctionBuilder;
use cranelift_module::Module;
use cranelift_object::ObjectModule;

use super::{
    Abi, CallArgumentKind, CallArgumentPlan, CallPlan, HiddenArgument, SignaturePlan, VaArgPlan,
    ValuePart, ValuePlan, VariadicProloguePlan, VariadicSpill, integer_type_of_size,
};
use crate::ir::types::{FunctionType, TypeId, TypeKind, TypeTable};
use crate::platform::LongDoubleFormat;

#[derive(Clone, Copy, Debug)]
pub(super) struct WindowsX64Abi;

pub(super) static WINDOWS_X64: WindowsX64Abi = WindowsX64Abi;

impl WindowsX64Abi {
    fn value_plan(&self, types: &TypeTable, ty: TypeId) -> Result<ValuePlan, String> {
        if types.is_record(ty) {
            let size = types
                .size_of(ty)
                .ok_or_else(|| format!("record {} has an incomplete type", types.type_name(ty)))?;
            if matches!(size, 1 | 2 | 4 | 8) {
                return Ok(ValuePlan::Direct {
                    size,
                    parts: vec![ValuePart {
                        offset: 0,
                        size,
                        ir_type: integer_type_of_size(size)?,
                    }],
                });
            }
            return Ok(ValuePlan::Indirect { size });
        }
        Ok(ValuePlan::Scalar)
    }
}

fn append_result(
    module: &ObjectModule,
    types: &TypeTable,
    result_ty: TypeId,
    plan: &ValuePlan,
    signature: &mut ir::Signature,
) -> Result<(), String> {
    match plan {
        ValuePlan::Scalar if types.is_void(result_ty) => Ok(()),
        ValuePlan::Scalar => {
            signature.returns.push(AbiParam::new(
                WINDOWS_X64.scalar_type(module, types, result_ty)?,
            ));
            Ok(())
        }
        ValuePlan::Direct { parts, .. } => {
            for part in parts {
                signature.returns.push(AbiParam::new(part.ir_type));
            }
            Ok(())
        }
        ValuePlan::Indirect { .. } => {
            signature
                .returns
                .push(AbiParam::new(module.target_config().pointer_type()));
            Ok(())
        }
        ValuePlan::Stack { .. } => {
            Err("Windows x64 results cannot be returned on the stack".into())
        }
    }
}

impl Abi for WindowsX64Abi {
    fn default_call_conv(&self) -> CallConv {
        CallConv::WindowsFastcall
    }

    fn frame_pointer_required(&self) -> bool {
        true
    }

    fn scalar_type(
        &self,
        module: &ObjectModule,
        types: &TypeTable,
        ty: TypeId,
    ) -> Result<ir::Type, String> {
        Ok(match types.kind(ty) {
            TypeKind::Bool | TypeKind::Char | TypeKind::SChar | TypeKind::UChar => ir_types::I8,
            TypeKind::Short | TypeKind::UShort => ir_types::I16,
            TypeKind::Int | TypeKind::UInt | TypeKind::Long | TypeKind::ULong => ir_types::I32,
            TypeKind::LongLong | TypeKind::ULongLong => ir_types::I64,
            TypeKind::Float => ir_types::F32,
            TypeKind::Double => ir_types::F64,
            TypeKind::LongDouble => {
                if types.long_double_format() != LongDoubleFormat::Double {
                    return Err("x87 long double is not supported by the Windows x64 ABI".into());
                }
                ir_types::F64
            }
            TypeKind::Pointer(_) => module.target_config().pointer_type(),
            _ => return Err(format!("unsupported scalar type {}", types.type_name(ty))),
        })
    }

    fn function_plan(
        &self,
        module: &ObjectModule,
        types: &TypeTable,
        function: &FunctionType,
        definition: bool,
    ) -> Result<SignaturePlan, String> {
        let result = self.value_plan(types, function.result)?;
        let sret = result.is_indirect();
        let mut signature = module.make_signature();
        if sret {
            signature
                .params
                .push(AbiParam::new(module.target_config().pointer_type()));
        }

        let mut parameters = Vec::with_capacity(function.parameters.len());
        for ty in &function.parameters {
            let plan = self.value_plan(types, *ty)?;
            match &plan {
                ValuePlan::Scalar => signature
                    .params
                    .push(AbiParam::new(self.scalar_type(module, types, *ty)?)),
                ValuePlan::Direct { parts, .. } => {
                    for part in parts {
                        signature.params.push(AbiParam::new(part.ir_type));
                    }
                }
                ValuePlan::Indirect { .. } => signature
                    .params
                    .push(AbiParam::new(module.target_config().pointer_type())),
                ValuePlan::Stack { .. } => {
                    return Err("Windows x64 ABI does not use stack aggregate parameters".into());
                }
            }
            parameters.push(plan);
        }

        let mut variadic = None;
        if function.variadic && definition {
            // Windows x64 assigns one positional slot to every parameter. The
            // unnamed GPR slots are recovered through extra formal parameters
            // and copied into the caller-provided home area.
            let named_slots = usize::from(sret) + function.parameters.len();
            for _ in named_slots..4 {
                signature
                    .params
                    .push(AbiParam::new(module.target_config().pointer_type()));
            }
            let spills = (named_slots..4)
                .map(|position| VariadicSpill {
                    argument_index: position,
                    displacement: 16 + position * 8,
                })
                .collect();
            variadic = Some(VariadicProloguePlan::WindowsX64 {
                spills,
                va_list_displacement: 16 + named_slots * 8,
            });
        }

        append_result(module, types, function.result, &result, &mut signature)?;
        Ok(SignaturePlan {
            signature,
            parameters,
            result,
            sret,
            variadic,
        })
    }

    fn call_plan(
        &self,
        module: &ObjectModule,
        types: &TypeTable,
        function: &FunctionType,
        argument_types: &[TypeId],
        direct_name: Option<&str>,
    ) -> Result<CallPlan, String> {
        let result = self.value_plan(types, function.result)?;
        let sret = result.is_indirect();
        let mut signature = module.make_signature();
        if sret {
            signature
                .params
                .push(AbiParam::new(module.target_config().pointer_type()));
        }

        let fixed = function.parameters.len();
        let mut arguments = Vec::with_capacity(argument_types.len());
        for (index, ty) in argument_types.iter().enumerate() {
            let value = self.value_plan(types, *ty)?;
            if function.variadic && index >= fixed {
                // The UCRT va_arg reader consumes one 8-byte positional slot.
                // Floating-point values travel as their GPR bit pattern here.
                signature.params.push(AbiParam::new(ir_types::I64));
                arguments.push(CallArgumentPlan {
                    value,
                    kind: CallArgumentKind::VariadicSlot,
                });
            } else {
                match &value {
                    ValuePlan::Scalar => signature
                        .params
                        .push(AbiParam::new(self.scalar_type(module, types, *ty)?)),
                    ValuePlan::Direct { parts, .. } => {
                        for part in parts {
                            signature.params.push(AbiParam::new(part.ir_type));
                        }
                    }
                    ValuePlan::Indirect { .. } => signature
                        .params
                        .push(AbiParam::new(module.target_config().pointer_type())),
                    ValuePlan::Stack { .. } => {
                        return Err(
                            "Windows x64 ABI does not use stack aggregate parameters".into()
                        );
                    }
                }
                arguments.push(CallArgumentPlan {
                    value,
                    kind: CallArgumentKind::Normal,
                });
            }
        }

        let mut hidden_arguments = Vec::new();
        let setjmp_with_frame = argument_types.len() == 1
            && direct_name.is_some_and(|name| {
                matches!(
                    name,
                    "setjmp"
                        | "setjmpex"
                        | "_setjmp"
                        | "_setjmpex"
                        | "__intrinsic_setjmp"
                        | "__intrinsic_setjmpex"
                )
            });
        if setjmp_with_frame {
            signature
                .params
                .push(AbiParam::new(module.target_config().pointer_type()));
            hidden_arguments.push(HiddenArgument::StackPointer);
        }

        append_result(module, types, function.result, &result, &mut signature)?;
        Ok(CallPlan {
            signature,
            arguments,
            result,
            sret,
            hidden_arguments,
            variadic_call: None,
        })
    }

    fn convert_variadic_scalar(
        &self,
        builder: &mut FunctionBuilder<'_>,
        types: &TypeTable,
        value: Value,
        ty: TypeId,
    ) -> Result<Value, String> {
        match types.kind(ty) {
            TypeKind::Double | TypeKind::LongDouble => {
                Ok(builder
                    .ins()
                    .bitcast(ir_types::I64, MemFlagsData::new(), value))
            }
            TypeKind::Float => {
                let bits = builder
                    .ins()
                    .bitcast(ir_types::I32, MemFlagsData::new(), value);
                Ok(builder.ins().uextend(ir_types::I64, bits))
            }
            TypeKind::Pointer(_) | TypeKind::LongLong | TypeKind::ULongLong => Ok(value),
            _ if types.is_integer(ty) => {
                let actual = builder.func.dfg.value_type(value);
                if actual == ir_types::I64 {
                    Ok(value)
                } else if types.integer_width(ty) == Some(32) && types.is_unsigned(ty) {
                    Ok(builder.ins().uextend(ir_types::I64, value))
                } else {
                    Ok(builder.ins().sextend(ir_types::I64, value))
                }
            }
            _ => Err("unsupported variadic argument".into()),
        }
    }

    fn initialize_va_list(
        &self,
        builder: &mut FunctionBuilder<'_>,
        _types: &TypeTable,
        variadic: &VariadicProloguePlan,
        pointer_ty: ir::Type,
        destination: Value,
        _save_area: Option<Value>,
    ) -> Result<(), String> {
        let VariadicProloguePlan::WindowsX64 {
            spills: _,
            va_list_displacement,
        } = variadic
        else {
            return Err("Windows x64 ABI received a non-Windows variadic plan".into());
        };
        let frame = builder.ins().get_frame_pointer(pointer_ty);
        let displacement = i64::try_from(*va_list_displacement)
            .map_err(|_| "variadic argument area is too large".to_string())?;
        let displacement = builder.ins().iconst(pointer_ty, displacement);
        let first_unnamed = builder.ins().iadd(frame, displacement);
        builder
            .ins()
            .store(MemFlagsData::new(), first_unnamed, destination, 0);
        Ok(())
    }

    fn copy_va_list(
        &self,
        builder: &mut FunctionBuilder<'_>,
        _types: &TypeTable,
        pointer_ty: ir::Type,
        destination: Value,
        source: Value,
    ) -> Result<(), String> {
        let value = builder
            .ins()
            .load(pointer_ty, MemFlagsData::new(), source, 0);
        builder
            .ins()
            .store(MemFlagsData::new(), value, destination, 0);
        Ok(())
    }

    fn va_arg_plan(&self, types: &TypeTable, ty: TypeId) -> Result<VaArgPlan, String> {
        let value = self.value_plan(types, ty)?;
        Ok(VaArgPlan::Slot {
            slot_size: 8,
            indirect: value.is_indirect(),
        })
    }
}
