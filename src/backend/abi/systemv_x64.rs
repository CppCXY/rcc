//! System V x86-64 (Linux) C ABI.
//!
//! The classifier follows the AMD64 psABI: aggregates are split into at most
//! two eightbytes, each classified as INTEGER or SSE. An aggregate is passed
//! entirely in registers only when every required register of both classes is
//! available; otherwise it is copied to the stack. Aggregates larger than two
//! eightbytes, and aggregates containing x87 `long double` as parameters, use
//! the MEMORY class.  An aggregate consisting of a single x87 `long double`
//! has the X87/X87UP return class; until x87 code generation exists, defining
//! or calling such a function is rejected rather than returning through the
//! wrong convention.

use cranelift_codegen::ir::types as ir_types;
use cranelift_codegen::ir::{
    self, AbiParam, ArgumentPurpose, InstBuilder, MemFlagsData, StackSlotData, StackSlotKind, Value,
};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::FunctionBuilder;
use cranelift_module::Module;
use cranelift_object::ObjectModule;

use super::{
    Abi, CallArgumentKind, CallArgumentPlan, CallPlan, SignaturePlan, VaArgPart, VaArgPlan,
    VaClass, ValuePart, ValuePlan, VariadicCallPlan, VariadicProloguePlan, VariadicSpill,
};
use crate::ir::types::{FunctionType, TypeId, TypeKind, TypeTable};
use crate::platform::LongDoubleFormat;

const GPR_COUNT: usize = 6;
const SSE_COUNT: usize = 8;
const REGISTER_SAVE_AREA_SIZE: usize = 176;
const REGISTER_SAVE_AREA_ALIGN: usize = 16;

#[derive(Clone, Copy, Debug)]
pub(super) struct SystemVX64Abi;

pub(super) static SYSTEMV_X64: SystemVX64Abi = SystemVX64Abi;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)] // "NO_CLASS" is the psABI spelling.
enum Class {
    NoClass,
    Integer,
    Sse,
    X87,
    X87Up,
    Memory,
}

impl Class {
    fn merge(self, other: Self) -> Self {
        if self == other {
            return self;
        }
        use Class::{Integer, Memory, NoClass, Sse, X87, X87Up};
        match (self, other) {
            (Memory, _) | (_, Memory) => Memory,
            (NoClass, class) | (class, NoClass) => class,
            (Integer, _) | (_, Integer) => Integer,
            (X87, _) | (_, X87) | (X87Up, _) | (_, X87Up) => Memory,
            (Sse, Sse) => Sse,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ArgState {
    gpr_used: usize,
    fp_used: usize,
    stack_offset: usize,
}

impl ArgState {
    fn new(sret: bool) -> Self {
        Self {
            gpr_used: usize::from(sret),
            fp_used: 0,
            stack_offset: 0,
        }
    }
}

#[derive(Clone, Debug)]
struct ClassifiedRecord {
    size: usize,
    align: usize,
    memory: bool,
    x87: bool,
    parts: Vec<ValuePart>,
}

impl SystemVX64Abi {
    fn value_scalar_type(
        &self,
        module: &ObjectModule,
        types: &TypeTable,
        ty: TypeId,
        allow_x87_placeholder: bool,
    ) -> Result<ir::Type, String> {
        if matches!(types.kind(ty), TypeKind::LongDouble)
            && types.long_double_format() != LongDoubleFormat::Double
        {
            if allow_x87_placeholder {
                return Ok(ir_types::F64);
            }
            return Err(
                "x87 long double scalar code generation is not implemented for System V x64".into(),
            );
        }
        self.scalar_type(module, types, ty)
    }

    fn classify_record(&self, types: &TypeTable, ty: TypeId) -> Result<ClassifiedRecord, String> {
        let size = types
            .size_of(ty)
            .ok_or_else(|| format!("record {} has an incomplete type", types.type_name(ty)))?;
        let align = types.align_of(ty).max(1);
        if size > 16 {
            return Ok(ClassifiedRecord {
                size,
                align,
                memory: true,
                x87: false,
                parts: Vec::new(),
            });
        }

        let mut classes = vec![Class::NoClass; size.div_ceil(8)];
        if !classify_into(types, ty, 0, &mut classes, size)? {
            return Ok(ClassifiedRecord {
                size,
                align,
                memory: true,
                x87: false,
                parts: Vec::new(),
            });
        }

        let has_x87 = classes
            .iter()
            .any(|class| matches!(class, Class::X87 | Class::X87Up));
        let x87 = has_x87 && classes.as_slice() == [Class::X87, Class::X87Up];
        let memory = !x87
            && (classes.contains(&Class::Memory)
                || (has_x87 && classes.as_slice() != [Class::X87, Class::X87Up]));
        if memory || x87 {
            return Ok(ClassifiedRecord {
                size,
                align,
                memory,
                x87,
                parts: Vec::new(),
            });
        }

        let mut parts = Vec::new();
        for (index, class) in classes.into_iter().enumerate() {
            let ir_type = match class {
                Class::NoClass => continue,
                Class::Integer => ir_types::I64,
                Class::Sse => ir_types::F64,
                Class::Memory | Class::X87 | Class::X87Up => {
                    return Ok(ClassifiedRecord {
                        size,
                        align,
                        memory: true,
                        x87: false,
                        parts: Vec::new(),
                    });
                }
            };
            let offset = index * 8;
            let part_size = size.saturating_sub(offset).min(8);
            parts.push(ValuePart {
                offset,
                size: part_size,
                ir_type,
            });
        }
        Ok(ClassifiedRecord {
            size,
            align,
            memory: false,
            x87: false,
            parts,
        })
    }

    fn argument_plan(
        &self,
        types: &TypeTable,
        ty: TypeId,
        state: &mut ArgState,
        allow_x87_placeholder: bool,
    ) -> Result<ValuePlan, String> {
        if types.is_record(ty) {
            let record = self.classify_record(types, ty)?;
            if !record.memory && !record.x87 {
                let gpr_needed = record
                    .parts
                    .iter()
                    .filter(|part| part.ir_type == ir_types::I64)
                    .count();
                let fp_needed = record
                    .parts
                    .iter()
                    .filter(|part| part.ir_type == ir_types::F64)
                    .count();
                if state.gpr_used + gpr_needed <= GPR_COUNT
                    && state.fp_used + fp_needed <= SSE_COUNT
                {
                    state.gpr_used += gpr_needed;
                    state.fp_used += fp_needed;
                    return Ok(ValuePlan::Direct {
                        size: record.size,
                        parts: record.parts,
                    });
                }
            }
            let align = record.align.max(8);
            if align > 16 {
                return Err(format!(
                    "over-aligned aggregate {} cannot be passed on the System V stack",
                    types.type_name(ty)
                ));
            }
            let padded = align_up(state.stack_offset, align);
            let padding = padded - state.stack_offset;
            state.stack_offset = padded + align_up(record.size.max(1), 8);
            return Ok(ValuePlan::Stack {
                size: record.size,
                align,
                padding,
            });
        }

        if types.is_void(ty) || types.is_aggregate(ty) || types.is_function(ty) {
            return Err(format!(
                "unsupported System V argument type {}",
                types.type_name(ty)
            ));
        }
        if types.is_integer(ty) || types.is_pointer(ty) {
            if state.gpr_used < GPR_COUNT {
                state.gpr_used += 1;
            } else {
                state.stack_offset += 8;
            }
            return Ok(ValuePlan::Scalar);
        }
        if types.is_float(ty) {
            if matches!(types.kind(ty), TypeKind::LongDouble)
                && types.long_double_format() != LongDoubleFormat::Double
                && !allow_x87_placeholder
            {
                return Err(
                    "x87 long double scalar parameters are not implemented for System V x64".into(),
                );
            }
            if state.fp_used < SSE_COUNT {
                state.fp_used += 1;
            } else {
                state.stack_offset += 8;
            }
            return Ok(ValuePlan::Scalar);
        }
        Err(format!(
            "unsupported System V argument type {}",
            types.type_name(ty)
        ))
    }

    fn result_plan(
        &self,
        types: &TypeTable,
        ty: TypeId,
        allow_x87_placeholder: bool,
    ) -> Result<ValuePlan, String> {
        if types.is_record(ty) {
            let record = self.classify_record(types, ty)?;
            if record.memory {
                return Ok(ValuePlan::Indirect { size: record.size });
            }
            if record.x87 {
                if allow_x87_placeholder {
                    return Ok(ValuePlan::Indirect { size: record.size });
                }
                return Err(
                    "x87 long double aggregate results are not implemented for System V x64".into(),
                );
            }
            return Ok(ValuePlan::Direct {
                size: record.size,
                parts: record.parts,
            });
        }
        if types.is_void(ty) {
            return Ok(ValuePlan::Scalar);
        }
        if types.is_integer(ty) || types.is_pointer(ty) || types.is_float(ty) {
            if matches!(types.kind(ty), TypeKind::LongDouble)
                && types.long_double_format() != LongDoubleFormat::Double
                && !allow_x87_placeholder
            {
                return Err(
                    "x87 long double scalar results are not implemented for System V x64".into(),
                );
            }
            return Ok(ValuePlan::Scalar);
        }
        Err(format!(
            "unsupported System V result type {}",
            types.type_name(ty)
        ))
    }

    fn push_argument_signature(
        &self,
        module: &ObjectModule,
        types: &TypeTable,
        ty: TypeId,
        plan: &ValuePlan,
        allow_x87_placeholder: bool,
        signature: &mut ir::Signature,
    ) -> Result<(), String> {
        let pointer_ty = module.target_config().pointer_type();
        match plan {
            ValuePlan::Scalar => {
                signature.params.push(AbiParam::new(self.value_scalar_type(
                    module,
                    types,
                    ty,
                    allow_x87_placeholder,
                )?));
            }
            ValuePlan::Direct { parts, .. } => {
                for part in parts {
                    signature.params.push(AbiParam::new(part.ir_type));
                }
            }
            ValuePlan::Stack { size, padding, .. } => {
                if *padding > 0 {
                    let padding = u32::try_from(*padding)
                        .map_err(|_| "aggregate alignment padding is too large".to_string())?;
                    signature.params.push(AbiParam::special(
                        pointer_ty,
                        ArgumentPurpose::StructArgument(padding),
                    ));
                }
                let size = u32::try_from(align_up((*size).max(1), 8))
                    .map_err(|_| "stack aggregate is too large".to_string())?;
                signature.params.push(AbiParam::special(
                    pointer_ty,
                    ArgumentPurpose::StructArgument(size),
                ));
            }
            ValuePlan::Indirect { .. } => {
                return Err(
                    "System V aggregates are not passed through an indirect pointer".into(),
                );
            }
        }
        Ok(())
    }

    fn append_result(
        &self,
        module: &ObjectModule,
        types: &TypeTable,
        result_ty: TypeId,
        plan: &ValuePlan,
        allow_x87_placeholder: bool,
        signature: &mut ir::Signature,
    ) -> Result<(), String> {
        match plan {
            ValuePlan::Scalar if types.is_void(result_ty) => {}
            ValuePlan::Scalar => {
                signature.returns.push(AbiParam::new(self.value_scalar_type(
                    module,
                    types,
                    result_ty,
                    allow_x87_placeholder,
                )?));
            }
            ValuePlan::Direct { parts, .. } => {
                for part in parts {
                    signature.returns.push(AbiParam::new(part.ir_type));
                }
            }
            ValuePlan::Indirect { .. } => {
                signature
                    .returns
                    .push(AbiParam::new(module.target_config().pointer_type()));
            }
            ValuePlan::Stack { .. } => {
                return Err("System V results cannot be returned on the stack".into());
            }
        }
        Ok(())
    }
}

impl Abi for SystemVX64Abi {
    fn default_call_conv(&self) -> CallConv {
        CallConv::SystemV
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
            TypeKind::Bool | TypeKind::Char | TypeKind::SChar | TypeKind::UChar => {
                if types.size_of(ty) == Some(1) {
                    ir_types::I8
                } else {
                    return Err(format!(
                        "unsupported scalar size for {}",
                        types.type_name(ty)
                    ));
                }
            }
            TypeKind::Short | TypeKind::UShort => {
                if types.size_of(ty) == Some(2) {
                    ir_types::I16
                } else {
                    return Err(format!(
                        "unsupported scalar size for {}",
                        types.type_name(ty)
                    ));
                }
            }
            TypeKind::Int | TypeKind::UInt => {
                if types.size_of(ty) == Some(4) {
                    ir_types::I32
                } else {
                    return Err(format!(
                        "unsupported scalar size for {}",
                        types.type_name(ty)
                    ));
                }
            }
            TypeKind::Long | TypeKind::ULong | TypeKind::LongLong | TypeKind::ULongLong => {
                if types.size_of(ty) == Some(8) {
                    ir_types::I64
                } else {
                    return Err(format!(
                        "unsupported scalar size for {}",
                        types.type_name(ty)
                    ));
                }
            }
            TypeKind::Float => ir_types::F32,
            TypeKind::Double => ir_types::F64,
            TypeKind::LongDouble => {
                if types.long_double_format() == LongDoubleFormat::Double {
                    ir_types::F64
                } else {
                    return Err(
                        "x87 long double scalar code generation is not implemented for System V x64"
                            .into(),
                    );
                }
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
        let allow_placeholder = !definition;
        let result = self.result_plan(types, function.result, allow_placeholder)?;
        let sret = result.is_indirect();
        let mut signature = module.make_signature();
        if sret {
            signature
                .params
                .push(AbiParam::new(module.target_config().pointer_type()));
        }

        let mut state = ArgState::new(sret);
        let mut parameters = Vec::with_capacity(function.parameters.len());
        for ty in &function.parameters {
            let plan = self.argument_plan(types, *ty, &mut state, allow_placeholder)?;
            self.push_argument_signature(
                module,
                types,
                *ty,
                &plan,
                allow_placeholder,
                &mut signature,
            )?;
            parameters.push(plan);
        }

        let mut variadic = None;
        if function.variadic && definition {
            let mut spills = Vec::new();
            for index in state.gpr_used..GPR_COUNT {
                let argument_index = signature.params.len();
                signature.params.push(AbiParam::new(ir_types::I64));
                spills.push(VariadicSpill {
                    argument_index,
                    displacement: index * 8,
                });
            }
            for index in state.fp_used..SSE_COUNT {
                let argument_index = signature.params.len();
                signature.params.push(AbiParam::new(ir_types::F64));
                spills.push(VariadicSpill {
                    argument_index,
                    displacement: 48 + index * 16,
                });
            }
            variadic = Some(VariadicProloguePlan::SystemVX64 {
                save_area_size: REGISTER_SAVE_AREA_SIZE,
                save_area_align: REGISTER_SAVE_AREA_ALIGN,
                spills,
                gpr_used: state.gpr_used,
                fp_used: state.fp_used,
                overflow_arg_offset: state.stack_offset,
            });
        }

        self.append_result(
            module,
            types,
            function.result,
            &result,
            allow_placeholder,
            &mut signature,
        )?;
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
        _direct_name: Option<&str>,
    ) -> Result<CallPlan, String> {
        let result = self.result_plan(types, function.result, false)?;
        let sret = result.is_indirect();
        let mut signature = module.make_signature();
        if sret {
            signature
                .params
                .push(AbiParam::new(module.target_config().pointer_type()));
        }

        let mut state = ArgState::new(sret);
        let mut arguments = Vec::with_capacity(argument_types.len());
        for ty in argument_types {
            let plan = self.argument_plan(types, *ty, &mut state, false)?;
            self.push_argument_signature(module, types, *ty, &plan, false, &mut signature)?;
            arguments.push(CallArgumentPlan {
                value: plan,
                kind: CallArgumentKind::Normal,
            });
        }

        let variadic_call = function.variadic.then_some(VariadicCallPlan::SystemV {
            vector_registers: state.fp_used,
        });

        self.append_result(
            module,
            types,
            function.result,
            &result,
            false,
            &mut signature,
        )?;
        Ok(CallPlan {
            signature,
            arguments,
            result,
            sret,
            hidden_arguments: Vec::new(),
            variadic_call,
        })
    }

    fn convert_variadic_scalar(
        &self,
        _builder: &mut FunctionBuilder<'_>,
        _types: &TypeTable,
        value: Value,
        _ty: TypeId,
    ) -> Result<Value, String> {
        // System V variadic arguments use the same register classes as named
        // arguments, and the lowering has already applied default promotions.
        Ok(value)
    }

    fn initialize_va_list(
        &self,
        builder: &mut FunctionBuilder<'_>,
        _types: &TypeTable,
        variadic: &VariadicProloguePlan,
        pointer_ty: ir::Type,
        destination: Value,
        save_area: Option<Value>,
    ) -> Result<(), String> {
        let VariadicProloguePlan::SystemVX64 {
            gpr_used,
            fp_used,
            overflow_arg_offset,
            ..
        } = variadic
        else {
            return Err("System V x64 ABI received a non-System-V variadic plan".into());
        };
        if *gpr_used > GPR_COUNT || *fp_used > SSE_COUNT {
            return Err("System V variadic register counts are out of range".into());
        }
        let save_area = save_area
            .ok_or_else(|| "System V variadic frame has no register-save area".to_string())?;
        let flags = MemFlagsData::new();
        let tag_slot =
            builder.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 24, 3));
        let tag = builder.ins().stack_addr(pointer_ty, tag_slot, 0);

        let gp_offset = builder.ins().iconst(ir_types::I32, (gpr_used * 8) as i64);
        builder.ins().store(flags, gp_offset, tag, 0);
        let fp_offset = builder
            .ins()
            .iconst(ir_types::I32, (48 + fp_used * 16) as i64);
        builder.ins().store(flags, fp_offset, tag, 4);

        let frame = builder.ins().get_frame_pointer(pointer_ty);
        let displacement = builder
            .ins()
            .iconst(pointer_ty, (16 + overflow_arg_offset) as i64);
        let overflow = builder.ins().iadd(frame, displacement);
        builder.ins().store(flags, overflow, tag, 8);
        builder.ins().store(flags, save_area, tag, 16);
        builder.ins().store(flags, tag, destination, 0);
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
        let flags = MemFlagsData::new();
        let original = builder.ins().load(pointer_ty, flags, source, 0);
        let tag_slot =
            builder.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, 24, 3));
        let copy = builder.ins().stack_addr(pointer_ty, tag_slot, 0);
        for offset in [0, 8, 16] {
            let value = builder.ins().load(ir_types::I64, flags, original, offset);
            builder.ins().store(flags, value, copy, offset);
        }
        builder.ins().store(flags, copy, destination, 0);
        Ok(())
    }

    fn va_arg_plan(&self, types: &TypeTable, ty: TypeId) -> Result<VaArgPlan, String> {
        if types.is_record(ty) {
            let record = self.classify_record(types, ty)?;
            let memory = record.memory || record.x87;
            let parts = if memory {
                Vec::new()
            } else {
                record
                    .parts
                    .into_iter()
                    .map(|part| VaArgPart {
                        offset: part.offset,
                        size: part.size,
                        class: if part.ir_type == ir_types::I64 {
                            VaClass::Integer
                        } else {
                            VaClass::Sse
                        },
                    })
                    .collect()
            };
            return Ok(VaArgPlan::SystemV {
                size: record.size,
                align: record.align,
                parts,
                memory,
            });
        }
        if types.is_integer(ty) || types.is_pointer(ty) || types.is_float(ty) {
            if matches!(types.kind(ty), TypeKind::LongDouble)
                && types.long_double_format() != LongDoubleFormat::Double
            {
                return Err("x87 long double va_arg is not implemented for System V x64".into());
            }
            let size = types
                .size_of(ty)
                .ok_or_else(|| format!("{} has no size", types.type_name(ty)))?;
            let class = if types.is_float(ty) && !matches!(types.kind(ty), TypeKind::LongDouble) {
                VaClass::Sse
            } else {
                VaClass::Integer
            };
            return Ok(VaArgPlan::SystemV {
                size,
                align: types.align_of(ty).max(1),
                parts: vec![VaArgPart {
                    offset: 0,
                    size,
                    class,
                }],
                memory: false,
            });
        }
        Err(format!(
            "unsupported System V va_arg type {}",
            types.type_name(ty)
        ))
    }

    fn pinned_register_required(&self) -> bool {
        true
    }
}

fn classify_into(
    types: &TypeTable,
    ty: TypeId,
    offset: usize,
    classes: &mut [Class],
    total_size: usize,
) -> Result<bool, String> {
    let size = match types.size_of(ty) {
        Some(size) => size,
        None => {
            return Err(format!(
                "aggregate field {} has an incomplete type",
                types.type_name(ty)
            ));
        }
    };
    if size == 0 {
        return Ok(true);
    }
    let Some(end) = offset.checked_add(size) else {
        return Ok(false);
    };
    if end > total_size {
        return Ok(false);
    }
    let class = match types.kind(ty) {
        TypeKind::LongDouble => {
            if !offset.is_multiple_of(types.align_of(ty).max(1)) || size != 16 {
                return Ok(false);
            }
            let first = offset / 8;
            let second = first + 1;
            if second >= classes.len() {
                return Ok(false);
            }
            classes[first] = classes[first].merge(Class::X87);
            classes[second] = classes[second].merge(Class::X87Up);
            return Ok(true);
        }
        TypeKind::Float | TypeKind::Double => Class::Sse,
        TypeKind::Bool
        | TypeKind::Char
        | TypeKind::SChar
        | TypeKind::UChar
        | TypeKind::Short
        | TypeKind::UShort
        | TypeKind::Int
        | TypeKind::UInt
        | TypeKind::Long
        | TypeKind::ULong
        | TypeKind::LongLong
        | TypeKind::ULongLong
        | TypeKind::Pointer(_) => Class::Integer,
        TypeKind::Array(element, Some(length)) => {
            let element_size = types.size_of(*element).ok_or_else(|| {
                format!("array element {} has no size", types.type_name(*element))
            })?;
            for index in 0..*length {
                let Some(element_offset) = index
                    .checked_mul(element_size)
                    .and_then(|relative| offset.checked_add(relative))
                else {
                    return Ok(false);
                };
                if !classify_into(types, *element, element_offset, classes, total_size)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        TypeKind::Struct(_) | TypeKind::Union(_) => {
            let record = types
                .record(ty)
                .ok_or_else(|| format!("missing record for {}", types.type_name(ty)))?;
            if !record.complete {
                return Err(format!("record {} is incomplete", types.type_name(ty)));
            }
            for field in &record.fields {
                let field_offset = field.offset;
                if !classify_into(types, field.ty, offset + field_offset, classes, total_size)? {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        _ => return Ok(false),
    };
    let first = offset / 8;
    let last = (end - 1) / 8;
    if first != last {
        // A scalar crossing an eightbyte boundary means the aggregate is not
        // naturally aligned (for example a packed structure).
        return Ok(false);
    }
    classes[first] = classes[first].merge(class);
    Ok(true)
}

fn align_up(value: usize, align: usize) -> usize {
    if align <= 1 {
        return value;
    }
    value.div_ceil(align).saturating_mul(align)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::types::Field;
    use crate::platform::TargetSpec;
    use cranelift_codegen::settings::{self, Configurable};
    use cranelift_module::default_libcall_names;
    use cranelift_object::ObjectBuilder;

    fn module() -> ObjectModule {
        let mut flags = settings::builder();
        flags.set("unwind_info", "true").unwrap();
        flags.set("preserve_frame_pointers", "true").unwrap();
        flags.set("enable_pinned_reg", "true").unwrap();
        let isa = cranelift_codegen::isa::lookup_by_name("x86_64-unknown-linux-gnu")
            .unwrap()
            .finish(settings::Flags::new(flags))
            .unwrap();
        let builder = ObjectBuilder::new(isa, "test", default_libcall_names()).unwrap();
        ObjectModule::new(builder)
    }

    fn types() -> TypeTable {
        TypeTable::new(TargetSpec::LINUX_X64_GNU.data_model())
    }

    fn record(types: &mut TypeTable, fields: &[(&str, TypeId)]) -> TypeId {
        let id = types.add_record(Some("R".into()), false);
        for (name, ty) in fields {
            types.records[id].fields.push(Field {
                name: Some((*name).into()),
                ty: *ty,
                offset: 0,
                align: None,
                bit_field: None,
            });
        }
        types.finish_record(id).unwrap();
        types.record_type(id, false)
    }

    fn union_record(types: &mut TypeTable, fields: &[(&str, TypeId)]) -> TypeId {
        let id = types.add_record(Some("U".into()), true);
        for (name, ty) in fields {
            types.records[id].fields.push(Field {
                name: Some((*name).into()),
                ty: *ty,
                offset: 0,
                align: None,
                bit_field: None,
            });
        }
        types.finish_record(id).unwrap();
        types.record_type(id, true)
    }

    fn pair(types: &mut TypeTable, first: TypeId, second: TypeId) -> TypeId {
        record(types, &[("first", first), ("second", second)])
    }

    fn function_type(result: TypeId, parameters: Vec<TypeId>, variadic: bool) -> FunctionType {
        FunctionType {
            result,
            parameters,
            variadic,
        }
    }

    fn part(offset: usize, size: usize, ir_type: ir::Type) -> (usize, usize, ir::Type) {
        (offset, size, ir_type)
    }

    #[test]
    fn classifies_integer_sse_and_mixed_aggregates() {
        let mut types = types();
        let integer = types.long_long();
        let floating = types.double();
        let float = types.primitive(TypeKind::Float);
        let byte = types.primitive(TypeKind::UChar);
        let int = types.int();

        let two_ints = pair(&mut types, integer, integer);
        let classified = SYSTEMV_X64.classify_record(&types, two_ints).unwrap();
        assert!(!classified.memory && !classified.x87);
        assert_eq!(
            classified
                .parts
                .iter()
                .map(|item| part(item.offset, item.size, item.ir_type))
                .collect::<Vec<_>>(),
            vec![part(0, 8, ir_types::I64), part(8, 8, ir_types::I64)]
        );

        let two_doubles = pair(&mut types, floating, floating);
        let classified = SYSTEMV_X64.classify_record(&types, two_doubles).unwrap();
        assert_eq!(
            classified
                .parts
                .iter()
                .map(|item| part(item.offset, item.size, item.ir_type))
                .collect::<Vec<_>>(),
            vec![part(0, 8, ir_types::F64), part(8, 8, ir_types::F64)]
        );

        let mixed = record(&mut types, &[("i", int), ("d", floating)]);
        let classified = SYSTEMV_X64.classify_record(&types, mixed).unwrap();
        assert_eq!(
            classified
                .parts
                .iter()
                .map(|item| part(item.offset, item.size, item.ir_type))
                .collect::<Vec<_>>(),
            vec![part(0, 8, ir_types::I64), part(8, 8, ir_types::F64)]
        );

        let mixed_reverse = record(&mut types, &[("d", floating), ("i", int)]);
        let classified = SYSTEMV_X64.classify_record(&types, mixed_reverse).unwrap();
        assert_eq!(
            classified
                .parts
                .iter()
                .map(|item| part(item.offset, item.size, item.ir_type))
                .collect::<Vec<_>>(),
            vec![part(0, 8, ir_types::F64), part(8, 8, ir_types::I64)]
        );

        // INTEGER wins when an integer and an SSE field share one eightbyte.
        let same_eightbyte = record(&mut types, &[("i", int), ("f", float)]);
        let classified = SYSTEMV_X64.classify_record(&types, same_eightbyte).unwrap();
        assert_eq!(
            classified
                .parts
                .iter()
                .map(|item| part(item.offset, item.size, item.ir_type))
                .collect::<Vec<_>>(),
            vec![part(0, 8, ir_types::I64)]
        );

        let floats = record(&mut types, &[("a", float), ("b", float), ("c", float)]);
        let classified = SYSTEMV_X64.classify_record(&types, floats).unwrap();
        assert_eq!(
            classified
                .parts
                .iter()
                .map(|item| part(item.offset, item.size, item.ir_type))
                .collect::<Vec<_>>(),
            vec![part(0, 8, ir_types::F64), part(8, 4, ir_types::F64)]
        );

        let bytes = types.array_of(byte, Some(9));
        let nine_bytes = record(&mut types, &[("bytes", bytes)]);
        let classified = SYSTEMV_X64.classify_record(&types, nine_bytes).unwrap();
        assert_eq!(
            classified
                .parts
                .iter()
                .map(|item| part(item.offset, item.size, item.ir_type))
                .collect::<Vec<_>>(),
            vec![part(0, 8, ir_types::I64), part(8, 1, ir_types::I64)]
        );
    }

    #[test]
    fn classifies_unions_large_records_and_x87_records() {
        let mut types = types();
        let integer = types.long_long();
        let floating = types.double();
        let long_double = types.long_double();
        let float = types.primitive(TypeKind::Float);

        let union_mixed = union_record(&mut types, &[("i", integer), ("d", floating)]);
        let classified = SYSTEMV_X64.classify_record(&types, union_mixed).unwrap();
        assert_eq!(
            classified
                .parts
                .iter()
                .map(|item| part(item.offset, item.size, item.ir_type))
                .collect::<Vec<_>>(),
            vec![part(0, 8, ir_types::I64)]
        );

        let floats = types.array_of(float, Some(2));
        let union_sse = union_record(&mut types, &[("f", floats), ("d", floating)]);
        let classified = SYSTEMV_X64.classify_record(&types, union_sse).unwrap();
        assert_eq!(
            classified
                .parts
                .iter()
                .map(|item| part(item.offset, item.size, item.ir_type))
                .collect::<Vec<_>>(),
            vec![part(0, 8, ir_types::F64)]
        );

        let union_memory = union_record(&mut types, &[("ld", long_double), ("d", floating)]);
        let classified = SYSTEMV_X64.classify_record(&types, union_memory).unwrap();
        assert!(classified.memory);
        assert!(!classified.x87);

        let long_double_record = record(&mut types, &[("value", long_double)]);
        let classified = SYSTEMV_X64
            .classify_record(&types, long_double_record)
            .unwrap();
        assert!(!classified.memory);
        assert!(classified.x87);
        assert!(classified.parts.is_empty());

        let large_array = types.array_of(integer, Some(3));
        let large = record(&mut types, &[("values", large_array)]);
        let classified = SYSTEMV_X64.classify_record(&types, large).unwrap();
        assert!(classified.memory);
        assert!(!classified.x87);
    }

    #[test]
    fn spreads_mixed_aggregates_across_independent_register_classes() {
        let mut types = types();
        let module = module();
        let int = types.int();
        let double = types.double();
        let mixed = record(&mut types, &[("i", int), ("d", double)]);
        let function = function_type(int, vec![mixed], false);
        let plan = SYSTEMV_X64
            .call_plan(&module, &types, &function, &[mixed], None)
            .unwrap();
        let parameter_types: Vec<_> = plan
            .signature
            .params
            .iter()
            .map(|parameter| parameter.value_type)
            .collect();
        assert_eq!(parameter_types, vec![ir_types::I64, ir_types::F64]);
        assert_eq!(plan.arguments.len(), 1);
        assert!(matches!(plan.arguments[0].value, ValuePlan::Direct { .. }));
        assert!(plan.variadic_call.is_none());
    }

    #[test]
    fn whole_aggregate_falls_back_to_stack_without_consuming_registers() {
        let mut types = types();
        let module = module();
        let long_long = types.long_long();
        let pair = pair(&mut types, long_long, long_long);
        let integer = types.int();
        let parameters = vec![integer, integer, integer, integer, integer, pair, integer];
        let function = function_type(integer, parameters.clone(), false);
        let plan = SYSTEMV_X64
            .call_plan(&module, &types, &function, &parameters, None)
            .unwrap();
        assert_eq!(plan.signature.params.len(), 7);
        assert!(matches!(
            plan.arguments[5].value,
            ValuePlan::Stack {
                size: 16,
                align: 8,
                padding: 0
            }
        ));
        assert_eq!(
            plan.signature.params[5].purpose,
            ArgumentPurpose::StructArgument(16)
        );
        assert_eq!(plan.signature.params[5].value_type, ir_types::I64);
        assert_eq!(plan.signature.params[6].value_type, ir_types::I32);
    }

    #[test]
    fn aligns_overaligned_stack_aggregates_with_struct_argument_padding() {
        let mut types = types();
        let module = module();
        let long_double = types.long_double();
        let long_double_record = record(&mut types, &[("value", long_double)]);
        let integer = types.int();
        let parameters = vec![
            integer,
            integer,
            integer,
            integer,
            integer,
            integer,
            integer,
            long_double_record,
        ];
        let function = function_type(integer, parameters.clone(), false);
        let plan = SYSTEMV_X64
            .call_plan(&module, &types, &function, &parameters, None)
            .unwrap();
        assert!(matches!(
            plan.arguments[7].value,
            ValuePlan::Stack {
                size: 16,
                align: 16,
                padding: 8
            }
        ));
        assert_eq!(plan.signature.params.len(), 9);
        assert_eq!(
            plan.signature.params[7].purpose,
            ArgumentPurpose::StructArgument(8)
        );
        assert_eq!(
            plan.signature.params[8].purpose,
            ArgumentPurpose::StructArgument(16)
        );
    }

    #[test]
    fn builds_variadic_function_register_save_plan() {
        let types = types();
        let module = module();
        let int = types.int();
        let double = types.double();
        let function = function_type(int, vec![int, double], true);
        let plan = SYSTEMV_X64
            .function_plan(&module, &types, &function, true)
            .unwrap();
        assert_eq!(
            plan.signature
                .params
                .iter()
                .map(|parameter| parameter.value_type)
                .collect::<Vec<_>>(),
            vec![
                ir_types::I32,
                ir_types::F64,
                ir_types::I64,
                ir_types::I64,
                ir_types::I64,
                ir_types::I64,
                ir_types::I64,
                ir_types::F64,
                ir_types::F64,
                ir_types::F64,
                ir_types::F64,
                ir_types::F64,
                ir_types::F64,
                ir_types::F64,
            ]
        );
        let Some(VariadicProloguePlan::SystemVX64 {
            save_area_size,
            save_area_align,
            spills,
            gpr_used,
            fp_used,
            overflow_arg_offset,
        }) = plan.variadic
        else {
            panic!("expected a System V variadic prologue");
        };
        assert_eq!(save_area_size, 176);
        assert_eq!(save_area_align, 16);
        assert_eq!(gpr_used, 1);
        assert_eq!(fp_used, 1);
        assert_eq!(overflow_arg_offset, 0);
        assert_eq!(spills.len(), 12);
        assert_eq!(spills[0].argument_index, 2);
        assert_eq!(spills[0].displacement, 8);
        assert_eq!(spills[4].argument_index, 6);
        assert_eq!(spills[4].displacement, 40);
        assert_eq!(spills[5].argument_index, 7);
        assert_eq!(spills[5].displacement, 64);
        assert_eq!(spills[11].argument_index, 13);
        assert_eq!(spills[11].displacement, 160);
    }

    #[test]
    fn variadic_calls_count_only_vector_registers_actually_used() {
        let mut types = types();
        let module = module();
        let double = types.double();
        let int = types.int();
        let pair = pair(&mut types, double, double);
        let parameters = vec![
            double, double, double, double, double, double, double, pair, double,
        ];
        let function = function_type(int, parameters.clone(), true);
        let plan = SYSTEMV_X64
            .call_plan(&module, &types, &function, &parameters, None)
            .unwrap();
        assert!(matches!(
            plan.arguments[7].value,
            ValuePlan::Stack {
                size: 16,
                align: 8,
                padding: 0
            }
        ));
        assert!(matches!(
            plan.variadic_call,
            Some(VariadicCallPlan::SystemV {
                vector_registers: 8
            })
        ));
    }

    #[test]
    fn plans_aggregate_returns_and_x87_placeholders() {
        let mut types = types();
        let module = module();
        let double = types.double();
        let pair = pair(&mut types, double, double);
        let function = function_type(pair, Vec::new(), false);
        let plan = SYSTEMV_X64
            .function_plan(&module, &types, &function, true)
            .unwrap();
        assert!(!plan.sret);
        assert_eq!(
            plan.signature
                .returns
                .iter()
                .map(|result| result.value_type)
                .collect::<Vec<_>>(),
            vec![ir_types::F64, ir_types::F64]
        );

        let long_long = types.long_long();
        let int = types.int();
        let large_array = types.array_of(long_long, Some(3));
        let large = record(&mut types, &[("values", large_array)]);
        let function = function_type(large, vec![int], false);
        let plan = SYSTEMV_X64
            .function_plan(&module, &types, &function, true)
            .unwrap();
        assert!(plan.sret);
        assert_eq!(
            plan.signature
                .returns
                .iter()
                .map(|result| result.value_type)
                .collect::<Vec<_>>(),
            vec![module.target_config().pointer_type()]
        );
        assert_eq!(
            plan.signature.params[0].value_type,
            module.target_config().pointer_type()
        );

        let long_double = types.long_double();
        let long_double_record = record(&mut types, &[("value", long_double)]);
        let function = function_type(long_double_record, Vec::new(), false);
        assert!(
            SYSTEMV_X64
                .function_plan(&module, &types, &function, true)
                .is_err()
        );
        assert!(
            SYSTEMV_X64
                .call_plan(&module, &types, &function, &[], None)
                .is_err()
        );
        let declaration = SYSTEMV_X64
            .function_plan(&module, &types, &function, false)
            .unwrap();
        assert!(declaration.sret);
    }

    #[test]
    fn long_double_scalars_are_rejected_but_declarations_can_be_imported() {
        let types = types();
        let module = module();
        let long_double = types.long_double();
        let function = function_type(long_double, vec![long_double], false);
        assert!(
            SYSTEMV_X64
                .function_plan(&module, &types, &function, true)
                .is_err()
        );
        let declaration = SYSTEMV_X64
            .function_plan(&module, &types, &function, false)
            .unwrap();
        assert_eq!(
            declaration
                .signature
                .params
                .iter()
                .map(|parameter| parameter.value_type)
                .collect::<Vec<_>>(),
            vec![ir_types::F64]
        );
        assert_eq!(
            declaration
                .signature
                .returns
                .iter()
                .map(|result| result.value_type)
                .collect::<Vec<_>>(),
            vec![ir_types::F64]
        );
        assert!(
            SYSTEMV_X64
                .call_plan(&module, &types, &function, &[long_double], None)
                .is_err()
        );
        assert!(SYSTEMV_X64.va_arg_plan(&types, long_double).is_err());
    }

    #[test]
    fn describes_va_arg_register_and_memory_classes() {
        let mut types = types();
        let double = types.double();
        let int = types.int();
        let pair = pair(&mut types, double, double);
        let mixed = record(&mut types, &[("i", int), ("d", double)]);
        let long_long = types.long_long();
        let array = types.array_of(long_long, Some(3));
        let large = record(&mut types, &[("values", array)]);
        let long_double = types.long_double();
        let long_double_record = record(&mut types, &[("value", long_double)]);

        let plan = SYSTEMV_X64.va_arg_plan(&types, types.int()).unwrap();
        assert!(matches!(
            plan,
            VaArgPlan::SystemV {
                size: 4,
                align: 4,
                ref parts,
                memory: false
            } if parts.len() == 1
                && parts[0].class == VaClass::Integer
                && parts[0].size == 4
        ));

        let plan = SYSTEMV_X64.va_arg_plan(&types, types.double()).unwrap();
        assert!(matches!(
            plan,
            VaArgPlan::SystemV {
                size: 8,
                align: 8,
                ref parts,
                memory: false
            } if parts.len() == 1 && parts[0].class == VaClass::Sse
        ));

        let plan = SYSTEMV_X64.va_arg_plan(&types, pair).unwrap();
        assert!(matches!(
            plan,
            VaArgPlan::SystemV {
                ref parts,
                memory: false,
                ..
            } if parts.len() == 2
                && parts.iter().all(|part| part.class == VaClass::Sse)
        ));

        let plan = SYSTEMV_X64.va_arg_plan(&types, mixed).unwrap();
        assert!(matches!(
            plan,
            VaArgPlan::SystemV {
                ref parts,
                memory: false,
                ..
            } if parts.iter().map(|part| part.class).collect::<Vec<_>>()
                == vec![VaClass::Integer, VaClass::Sse]
        ));

        let plan = SYSTEMV_X64.va_arg_plan(&types, large).unwrap();
        assert!(matches!(plan, VaArgPlan::SystemV { memory: true, .. }));

        let plan = SYSTEMV_X64.va_arg_plan(&types, long_double_record).unwrap();
        assert!(matches!(plan, VaArgPlan::SystemV { memory: true, .. }));
    }

    #[test]
    fn variadic_overflow_area_follows_named_stack_arguments() {
        let mut types = types();
        let module = module();
        let integer = types.int();
        let long_double = types.long_double();
        let long_double_record = record(&mut types, &[("value", long_double)]);
        let mut parameters = vec![integer; 7];
        parameters.push(long_double_record);
        let function = function_type(integer, parameters.clone(), true);
        let plan = SYSTEMV_X64
            .function_plan(&module, &types, &function, true)
            .unwrap();
        assert_eq!(plan.signature.params.len(), 17);
        assert_eq!(
            plan.signature.params[7].purpose,
            ArgumentPurpose::StructArgument(8)
        );
        assert_eq!(
            plan.signature.params[8].purpose,
            ArgumentPurpose::StructArgument(16)
        );
        let Some(VariadicProloguePlan::SystemVX64 {
            spills,
            gpr_used,
            fp_used,
            overflow_arg_offset,
            ..
        }) = plan.variadic
        else {
            panic!("expected a System V variadic prologue");
        };
        assert_eq!(gpr_used, 6);
        assert_eq!(fp_used, 0);
        assert_eq!(overflow_arg_offset, 32);
        assert_eq!(spills.len(), 8);
        assert_eq!(spills[0].argument_index, 9);
        assert_eq!(spills[0].displacement, 48);
        assert_eq!(spills[7].argument_index, 16);
        assert_eq!(spills[7].displacement, 160);
    }
}
