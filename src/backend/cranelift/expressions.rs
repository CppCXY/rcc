use super::emitter::*;
use super::*;

impl Emitter<'_, '_> {
    // -----------------------------------------------------------------
    // Expressions
    // -----------------------------------------------------------------

    pub(super) fn condition(&mut self, expression: ExprId) -> Result<Value, String> {
        let ty = self.ty(expression);
        let value = self.eval_scalar(expression)?;
        self.truthy(value, ty)
    }

    pub(super) fn truthy(&mut self, value: Value, ty: TypeId) -> Result<Value, String> {
        Ok(match self.program.types.kind(ty) {
            TypeKind::Float | TypeKind::Double | TypeKind::LongDouble => {
                let zero = if matches!(self.program.types.kind(ty), TypeKind::Float) {
                    self.builder.ins().f32const(0.0)
                } else {
                    self.builder.ins().f64const(0.0)
                };
                self.builder.ins().fcmp(FloatCC::NotEqual, value, zero)
            }
            TypeKind::Void
            | TypeKind::Array(_, _)
            | TypeKind::Function(_)
            | TypeKind::Struct(_)
            | TypeKind::Union(_) => {
                return Err(format!(
                    "cannot test value of type {}",
                    self.program.types.type_name(ty)
                ));
            }
            _ => self.builder.ins().icmp_imm_s(IntCC::NotEqual, value, 0),
        })
    }

    pub(super) fn eval(&mut self, expression: ExprId) -> Result<Option<Value>, String> {
        let node = self.expr(expression);
        match &node.kind {
            hir::ExprKind::Assign {
                op: None,
                target,
                value,
                ..
            } if self.program.types.is_record(self.ty(*target)) => {
                let target_ty = self.ty(*target);
                let volatile = self.program.types.qualifiers(target_ty).is_volatile
                    || self.program.types.qualifiers(self.ty(*value)).is_volatile;
                let destination = self.addr(*target)?;
                let source = self.addr(*value)?;
                let size = self
                    .program
                    .types
                    .size_of(target_ty)
                    .ok_or_else(|| "aggregate assignment has incomplete type".to_string())?;
                self.copy_bytes_with_flags(destination, 0, source, 0, size, volatile)?;
                Ok(None)
            }
            hir::ExprKind::Comma(expressions) => {
                let mut last = None;
                for expression in expressions {
                    last = self.eval(*expression)?;
                }
                Ok(last)
            }
            _ if self.program.types.is_void(node.ty) => {
                self.eval_void(expression)?;
                Ok(None)
            }
            _ if self.program.types.is_aggregate(node.ty) => {
                if matches!(
                    node.kind,
                    hir::ExprKind::Call { .. }
                        | hir::ExprKind::Conditional { .. }
                        | hir::ExprKind::Comma(_)
                        | hir::ExprKind::VaArg { .. }
                ) {
                    let _ = self.addr(expression)?;
                }
                Ok(None)
            }
            _ => Ok(Some(self.eval_scalar(expression)?)),
        }
    }

    pub(super) fn eval_void(&mut self, expression: ExprId) -> Result<(), String> {
        let node = self.expr(expression);
        match node.kind {
            hir::ExprKind::Cast(inner) => {
                if !self.program.types.is_void(self.ty(inner)) {
                    let _ = self.eval_scalar(inner)?;
                } else {
                    self.eval_void(inner)?;
                }
                Ok(())
            }
            hir::ExprKind::Call { callee, arguments } => {
                let _ = self.emit_call(callee, &arguments)?;
                Ok(())
            }
            hir::ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                let then_block = self.new_block();
                let else_block = self.new_block();
                let merge_block = self.new_block();
                let condition = self.condition(condition)?;
                self.builder
                    .ins()
                    .brif(condition, then_block, &[], else_block, &[]);
                self.terminated = true;
                self.switch_to(then_block);
                self.eval_void(then_expr)?;
                self.jump_to(merge_block);
                self.switch_to(else_block);
                self.eval_void(else_expr)?;
                self.jump_to(merge_block);
                self.switch_to(merge_block);
                Ok(())
            }
            hir::ExprKind::Comma(expressions) => {
                for expression in expressions {
                    self.eval(expression)?;
                }
                Ok(())
            }
            hir::ExprKind::VaStart { list } => self.va_start(list),
            hir::ExprKind::VaEnd { list } => {
                let _ = self.eval_scalar(list)?;
                Ok(())
            }
            hir::ExprKind::VaCopy {
                destination,
                source,
            } => self.va_copy(destination, source),
            _ => {
                let _ = self.eval(expression)?;
                Ok(())
            }
        }
    }

    pub(super) fn eval_scalar(&mut self, expression: ExprId) -> Result<Value, String> {
        let node = self.expr(expression);
        let at = node.offset;
        let ty = node.ty;
        Ok(match node.kind {
            hir::ExprKind::Int(value) => {
                let ir_ty = self.ir_type(ty)?;
                self.builder.ins().iconst(ir_ty, value as i64)
            }
            hir::ExprKind::LabelAddress(id) => {
                let ir_ty = self.ir_type(ty)?;
                self.builder.ins().iconst(ir_ty, id as i64)
            }
            hir::ExprKind::Float(value) => {
                if matches!(self.program.types.kind(ty), TypeKind::Float) {
                    self.builder.ins().f32const(value as f32)
                } else {
                    self.builder.ins().f64const(value)
                }
            }
            hir::ExprKind::Local(local) => {
                if let Some(variable) = self.variables.get(&local).copied() {
                    self.builder.use_var(variable)
                } else {
                    let address = self.local_addr(local)?;
                    self.load_at(address, 0, ty)?
                }
            }
            hir::ExprKind::Global(_)
            | hir::ExprKind::String(_)
            | hir::ExprKind::Deref(_)
            | hir::ExprKind::Member { .. }
            | hir::ExprKind::Index { .. } => {
                let address = self.addr(expression)?;
                self.load_at(address, 0, ty)?
            }
            hir::ExprKind::Function(_) => {
                return Err(self.frontend.error(at, "function used without decay"));
            }
            hir::ExprKind::Decay(inner) | hir::ExprKind::AddressOf(inner) => self.addr(inner)?,
            hir::ExprKind::Cast(inner) => {
                let inner_ty = self.ty(inner);
                let value = self.eval_scalar(inner)?;
                self.convert_scalar(value, inner_ty, ty, at)?
            }
            hir::ExprKind::Unary { op, operand } => {
                let operand_ty = self.ty(operand);
                let value = self.eval_scalar(operand)?;
                match op {
                    UnaryOp::Plus => value,
                    UnaryOp::Negate => {
                        if self.program.types.is_float(ty) {
                            self.builder.ins().fneg(value)
                        } else {
                            self.builder.ins().ineg(value)
                        }
                    }
                    UnaryOp::BitNot => self.builder.ins().bnot(value),
                    UnaryOp::LogicalNot => {
                        let truth = self.truthy(value, operand_ty)?;
                        let zero = self.builder.ins().iconst(types::I8, 0);
                        let inverted = self.builder.ins().icmp(IntCC::Equal, truth, zero);
                        self.builder.ins().uextend(types::I32, inverted)
                    }
                }
            }
            hir::ExprKind::Binary { op, left, right } => {
                self.binary_expression(op, left, right, ty, at)?
            }
            hir::ExprKind::Assign {
                op,
                op_ty,
                target,
                value,
            } => self.assign_expression(op, op_ty, target, value, at)?,
            hir::ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } => {
                let ir_ty = self.ir_type(ty)?;
                let size =
                    self.program.types.size_of(ty).ok_or_else(|| {
                        self.frontend.error(at, "conditional has incomplete type")
                    })?;
                let align = self.program.types.align_of(ty).max(1).min(16);
                let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
                    StackSlotKind::ExplicitSlot,
                    u32::try_from(size).map_err(|_| "conditional result is too large")?,
                    align.trailing_zeros() as u8,
                ));
                let pointer = self.ptr_ty();
                let address = self.builder.ins().stack_addr(pointer, slot, 0);
                let then_block = self.new_block();
                let else_block = self.new_block();
                let merge_block = self.new_block();
                let condition = self.condition(condition)?;
                self.builder
                    .ins()
                    .brif(condition, then_block, &[], else_block, &[]);
                self.terminated = true;
                self.switch_to(then_block);
                let value = self.eval_scalar(then_expr)?;
                self.builder.ins().store(self.mem_flags, value, address, 0);
                self.jump_to(merge_block);
                self.switch_to(else_block);
                let value = self.eval_scalar(else_expr)?;
                self.builder.ins().store(self.mem_flags, value, address, 0);
                self.jump_to(merge_block);
                self.switch_to(merge_block);
                self.builder.ins().load(ir_ty, self.mem_flags, address, 0)
            }
            hir::ExprKind::Comma(expressions) => {
                for expression in &expressions[..expressions.len().saturating_sub(1)] {
                    self.eval(*expression)?;
                }
                let last = expressions
                    .last()
                    .ok_or_else(|| self.frontend.error(at, "empty comma expression"))?;
                self.eval_scalar(*last)?
            }
            hir::ExprKind::IncDec {
                target,
                delta,
                prefix,
            } => self.inc_dec(target, delta, prefix, at)?,
            hir::ExprKind::Call { callee, arguments } => self
                .emit_call(callee, &arguments)?
                .ok_or_else(|| self.frontend.error(at, "void function used as a value"))?,
            hir::ExprKind::VaArg { .. } => {
                let address = self.addr(expression)?;
                self.load_at(address, 0, ty)?
            }
            hir::ExprKind::VaStart { .. }
            | hir::ExprKind::VaEnd { .. }
            | hir::ExprKind::VaCopy { .. } => {
                return Err(self.frontend.error(at, "va_list operation used as a value"));
            }
        })
    }

    pub(super) fn addr(&mut self, expression: ExprId) -> Result<Value, String> {
        let node = self.expr(expression);
        match node.kind {
            hir::ExprKind::Local(local) => self.local_addr(local),
            hir::ExprKind::Global(global) => self.global_addr(global),
            hir::ExprKind::Function(function) => self.function_addr(function),
            hir::ExprKind::String(bytes) => self.string_addr(&bytes),
            hir::ExprKind::Deref(inner) => self.eval_scalar(inner),
            hir::ExprKind::VaArg { list } => self.va_arg_address(list, node.ty),
            hir::ExprKind::Decay(inner)
                if matches!(
                    self.program.types.kind(self.ty(inner)),
                    TypeKind::Array(_, _) | TypeKind::Function(_)
                ) =>
            {
                self.addr(inner)
            }
            hir::ExprKind::Member { base, offset } => {
                let base = self.addr(base)?;
                if offset == 0 {
                    Ok(base)
                } else {
                    let offset = i64::try_from(offset).map_err(|_| "member offset is too large")?;
                    Ok(self.builder.ins().iadd_imm_s(base, offset))
                }
            }
            hir::ExprKind::Index { base, index } => {
                let pointer = self.eval_scalar(base)?;
                let pointer_ty = self.ty(base);
                let element_size = self
                    .program
                    .types
                    .pointee(pointer_ty)
                    .and_then(|element| self.program.types.size_of(element))
                    .ok_or_else(|| {
                        self.frontend
                            .error(node.offset, "subscripted type has no size")
                    })?;
                let index_ty = self.ty(index);
                let index = self.eval_scalar(index)?;
                let index = self.extend_to_i64(index, index_ty, node.offset)?;
                let offset = if element_size == 1 {
                    index
                } else {
                    let stride = self.builder.ins().iconst(types::I64, element_size as i64);
                    self.builder.ins().imul(index, stride)
                };
                Ok(self.builder.ins().iadd(pointer, offset))
            }
            hir::ExprKind::Call { callee, arguments } if self.program.types.is_record(node.ty) => {
                self.emit_call(callee, &arguments)?.ok_or_else(|| {
                    self.frontend
                        .error(node.offset, "aggregate call returned no value")
                })
            }
            hir::ExprKind::Conditional {
                condition,
                then_expr,
                else_expr,
            } if self.program.types.is_record(node.ty) => {
                let size = self.program.types.size_of(node.ty).ok_or_else(|| {
                    self.frontend
                        .error(node.offset, "incomplete conditional result")
                })?;
                let align = self.program.types.align_of(node.ty).max(1);
                let (_, result) = self.temp_slot(size, align)?;
                let then_block = self.new_block();
                let else_block = self.new_block();
                let merge_block = self.new_block();
                let condition = self.condition(condition)?;
                self.builder
                    .ins()
                    .brif(condition, then_block, &[], else_block, &[]);
                self.terminated = true;
                self.switch_to(then_block);
                let source = self.addr(then_expr)?;
                let volatile = self
                    .program
                    .types
                    .qualifiers(self.ty(then_expr))
                    .is_volatile;
                self.copy_bytes_with_flags(result, 0, source, 0, size, volatile)?;
                self.jump_to(merge_block);
                self.switch_to(else_block);
                let source = self.addr(else_expr)?;
                let volatile = self
                    .program
                    .types
                    .qualifiers(self.ty(else_expr))
                    .is_volatile;
                self.copy_bytes_with_flags(result, 0, source, 0, size, volatile)?;
                self.jump_to(merge_block);
                self.switch_to(merge_block);
                Ok(result)
            }
            hir::ExprKind::Comma(expressions) => {
                for expression in &expressions[..expressions.len().saturating_sub(1)] {
                    self.eval(*expression)?;
                }
                let last = expressions
                    .last()
                    .ok_or_else(|| self.frontend.error(node.offset, "empty comma expression"))?;
                self.addr(*last)
            }
            _ => Err(self
                .frontend
                .error(node.offset, "expression is not addressable")),
        }
    }
}
