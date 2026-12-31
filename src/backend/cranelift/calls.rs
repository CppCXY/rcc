use super::emitter::*;
use super::*;

impl Emitter<'_, '_> {
    pub(super) fn emit_call(
        &mut self,
        callee: ExprId,
        arguments: &[ExprId],
    ) -> Result<Option<Value>, String> {
        let callee_expr = self.expr(callee);
        let callee_ty = callee_expr.ty;
        let TypeKind::Pointer(pointee) = self.program.types.kind(callee_ty).clone() else {
            return Err(self
                .frontend
                .error(callee_expr.offset, "called object is not callable"));
        };
        let TypeKind::Function(function_type) = self.program.types.kind(pointee).clone() else {
            return Err(self
                .frontend
                .error(callee_expr.offset, "called object is not callable"));
        };
        let direct_function = self.direct_function_id(callee);
        // Keep the existing evaluation order for function pointers and other
        // indirect callees: the callee expression is evaluated before the
        // arguments.  A direct function designator is a pure address and can
        // be turned into a direct call once the ABI plan is known.
        let mut target = if direct_function.is_none() {
            Some(self.eval_scalar(callee)?)
        } else {
            None
        };
        let argument_types: Vec<TypeId> = arguments
            .iter()
            .map(|argument| self.ty(*argument))
            .collect();
        for (argument, argument_ty) in arguments.iter().zip(&argument_types) {
            if self.program.types.is_void(*argument_ty)
                || self.program.types.is_aggregate(*argument_ty)
                    && !self.program.types.is_record(*argument_ty)
            {
                return Err(self.frontend.error(
                    self.program.expr(*argument).offset,
                    "cannot pass this argument by value",
                ));
            }
        }
        let direct_name = direct_function.map(|id| self.program.functions[id].name.clone());
        let plan = self.abi.call_plan(
            self.module,
            &self.program.types,
            &function_type,
            &argument_types,
            direct_name.as_deref(),
        )?;
        let direct_function = direct_function.filter(|function_id| {
            !function_type.variadic
                && plan.variadic_call.is_none()
                && plan.hidden_arguments.is_empty()
                && self.functions[*function_id].is_some_and(|function_id| {
                    self.module
                        .declarations()
                        .get_function_decl(function_id)
                        .signature
                        == plan.signature
                })
        });
        let abi::CallPlan {
            signature: raw_signature,
            arguments: argument_plans,
            result: result_plan,
            sret,
            hidden_arguments,
            variadic_call,
        } = plan;
        if argument_plans.len() != arguments.len() {
            return Err(format!(
                "ABI call plan has {} arguments for {} source arguments",
                argument_plans.len(),
                arguments.len()
            ));
        }
        if direct_function.is_none() && target.is_none() {
            target = Some(self.eval_scalar(callee)?);
        }
        let result_address = if let Some(size) = result_plan.aggregate_size() {
            let align = self.program.types.align_of(function_type.result).max(1);
            Some(self.temp_slot(size, align)?.1)
        } else {
            None
        };

        let mut values = Vec::with_capacity(raw_signature.params.len());
        if sret {
            values.push(
                result_address.ok_or_else(|| "missing aggregate result storage".to_string())?,
            );
        }
        for (argument, argument_plan) in arguments.iter().zip(&argument_plans) {
            let argument_ty = self.ty(*argument);
            match argument_plan.kind {
                CallArgumentKind::Normal => match &argument_plan.value {
                    ValuePlan::Scalar => {
                        let value = self.eval_scalar(*argument)?;
                        let ir_ty = self.ir_type(argument_ty)?;
                        if self.builder.func.dfg.value_type(value) != ir_ty {
                            return Err("internal argument type mismatch".into());
                        }
                        values.push(value);
                    }
                    ValuePlan::Direct { parts, .. } => {
                        let source = self.addr(*argument)?;
                        for part in parts {
                            values.push(self.load_aggregate_part(
                                source,
                                part,
                                self.program.types.qualifiers(argument_ty).is_volatile,
                            )?);
                        }
                    }
                    ValuePlan::Indirect { size } => {
                        let source = self.addr(*argument)?;
                        let align = self.program.types.align_of(argument_ty).max(1);
                        let (_, copy) = self.temp_slot(*size, align)?;
                        self.copy_bytes_with_flags(
                            copy,
                            0,
                            source,
                            0,
                            *size,
                            self.program.types.qualifiers(argument_ty).is_volatile,
                        )?;
                        values.push(copy);
                    }
                    ValuePlan::Stack {
                        size,
                        align,
                        padding,
                    } => {
                        self.push_stack_argument(&mut values, *argument, *size, *align, *padding)?;
                    }
                },
                CallArgumentKind::VariadicSlot => match &argument_plan.value {
                    ValuePlan::Scalar => {
                        let value = self.eval_scalar(*argument)?;
                        let value = self.abi.convert_variadic_scalar(
                            &mut self.builder,
                            &self.program.types,
                            value,
                            argument_ty,
                        )?;
                        values.push(value);
                    }
                    ValuePlan::Direct { parts, .. } => {
                        if parts.len() != 1 {
                            return Err(
                                "variadic direct aggregate requires a single ABI part".into()
                            );
                        }
                        let source = self.addr(*argument)?;
                        let bits = self.load_aggregate_part(
                            source,
                            &parts[0],
                            self.program.types.qualifiers(argument_ty).is_volatile,
                        )?;
                        let value = self.extend_aggregate_bits(bits)?;
                        values.push(value);
                    }
                    ValuePlan::Indirect { size } => {
                        let source = self.addr(*argument)?;
                        let align = self.program.types.align_of(argument_ty).max(1);
                        let (_, copy) = self.temp_slot(*size, align)?;
                        self.copy_bytes_with_flags(
                            copy,
                            0,
                            source,
                            0,
                            *size,
                            self.program.types.qualifiers(argument_ty).is_volatile,
                        )?;
                        values.push(copy);
                    }
                    ValuePlan::Stack {
                        size,
                        align,
                        padding,
                    } => {
                        self.push_stack_argument(&mut values, *argument, *size, *align, *padding)?;
                    }
                },
            }
        }
        for hidden in hidden_arguments {
            match hidden {
                HiddenArgument::StackPointer => {
                    let pointer_ty = self.ptr_ty();
                    values.push(self.builder.ins().get_stack_pointer(pointer_ty));
                }
            }
        }
        if values.len() != raw_signature.params.len() {
            return Err(format!(
                "ABI call plan expects {} physical arguments but lowered {}",
                raw_signature.params.len(),
                values.len()
            ));
        }
        let call = if let Some(function_id) = direct_function {
            let function_id = self.functions[function_id]
                .ok_or_else(|| "missing direct function symbol".to_string())?;
            let callee = self
                .module
                .declare_func_in_func(function_id, self.builder.func);
            // A direct call can use a PC-relative relocation even when the
            // target is imported or preemptible (ELF PLT32 / COFF REL32).
            // Function-address references keep Cranelift's conservative
            // distance so their semantics stay unchanged.
            self.builder.func.dfg.ext_funcs[callee].colocated = true;
            self.builder.ins().call(callee, &values)
        } else {
            let target = target.ok_or_else(|| "call is missing its target".to_string())?;
            match variadic_call {
                Some(VariadicCallPlan::SystemV { vector_registers }) => self
                    .emit_systemv_variadic_call(raw_signature, &values, target, vector_registers)?,
                None => {
                    let signature = self.builder.func.import_signature(raw_signature);
                    self.builder.ins().call_indirect(signature, target, &values)
                }
            }
        };
        match result_plan {
            ValuePlan::Scalar if self.program.types.is_void(function_type.result) => Ok(None),
            ValuePlan::Scalar => {
                let results = self.builder.inst_results(call);
                Ok(results.first().copied())
            }
            ValuePlan::Direct { parts, .. } => {
                let returned = self.builder.inst_results(call).to_vec();
                if returned.len() != parts.len() {
                    return Err(format!(
                        "ABI call plan expects {} return parts but lowered {}",
                        parts.len(),
                        returned.len()
                    ));
                }
                let address =
                    result_address.ok_or_else(|| "missing aggregate result storage".to_string())?;
                for (part, value) in parts.iter().zip(returned) {
                    self.store_aggregate_part(address, part, value, false)?;
                }
                Ok(Some(address))
            }
            ValuePlan::Indirect { .. } => Ok(result_address),
            ValuePlan::Stack { .. } => {
                Err("aggregate call results cannot be returned on the stack".into())
            }
        }
    }

    pub(super) fn push_stack_argument(
        &mut self,
        values: &mut Vec<Value>,
        argument: ExprId,
        size: usize,
        align: usize,
        padding: usize,
    ) -> Result<(), String> {
        if padding > 0 {
            let (_, pad) = self.temp_slot(padding, 8)?;
            self.zero_range(pad, 0, padding)?;
            values.push(pad);
        }
        let rounded = size.max(1).div_ceil(8).saturating_mul(8);
        let (_, copy) = self.temp_slot(rounded, align.max(8))?;
        self.zero_range(copy, 0, rounded)?;
        let source = self.addr(argument)?;
        self.copy_bytes_with_flags(
            copy,
            0,
            source,
            0,
            size,
            self.program.types.qualifiers(self.ty(argument)).is_volatile,
        )?;
        values.push(copy);
        Ok(())
    }

    pub(super) fn emit_systemv_variadic_call(
        &mut self,
        signature: ir::Signature,
        values: &[Value],
        target: Value,
        vector_registers: usize,
    ) -> Result<ir::Inst, String> {
        if vector_registers > 8 {
            return Err("System V variadic call uses more than eight vector registers".into());
        }
        let name = format!(
            ".rcc.vararg.{}.{}",
            self.function_id, self.variadic_thunk_counter
        );
        self.variadic_thunk_counter += 1;
        let thunk = self
            .module
            .declare_function(&name, Linkage::Local, &signature)
            .map_err(|error| format!("cannot declare System V variadic thunk: {error}"))?;
        let bytes = [0xB8, vector_registers as u8, 0, 0, 0, 0x41, 0xFF, 0xE7];
        self.module
            .define_function_bytes(thunk, 1, &bytes, &[])
            .map_err(|error| format!("cannot define System V variadic thunk: {error}"))?;
        let thunk = self.module.declare_func_in_func(thunk, self.builder.func);
        let pointer_ty = self.ptr_ty();
        let saved = self.builder.ins().get_pinned_reg(pointer_ty);
        self.builder.ins().set_pinned_reg(target);
        let call = self.builder.ins().call(thunk, values);
        self.builder.ins().set_pinned_reg(saved);
        Ok(call)
    }

    pub(super) fn direct_function_id(&self, expression: ExprId) -> Option<FunctionId> {
        let node = self.expr(expression);
        match node.kind {
            hir::ExprKind::Function(id) => Some(id),
            hir::ExprKind::Decay(inner) | hir::ExprKind::Cast(inner) => {
                self.direct_function_id(inner)
            }
            _ => None,
        }
    }
}
